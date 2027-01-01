use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use super::match_runner::Workspace;
use super::{MatchEvidence, RendezvousDiagnosticReport, matrix};

const REPORT: &str = "diagnostic_report.json";

pub(super) fn validate_dir(report: &RendezvousDiagnosticReport, dir: &Path) -> Result<()> {
    report.validate_boundary(&dir.join(REPORT))?;
    let run = dir
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("run-"))
        .context("expected a numbered rendezvous run directory")?;
    ensure!(
        run.len() >= 2
            && run.bytes().all(|b| b.is_ascii_digit())
            && std::path::absolute(dir)?
                == std::env::current_dir()?
                    .join("logs/fragpipe/rendezvous-1v1")
                    .join(format!("run-{run}"))
            && !dir.components().any(|c| c == Component::ParentDir)
            && !dir.ancestors().take(4).any(Path::is_symlink),
        "invalid rendezvous diagnostic directory"
    );
    ensure!(
        !report
            .full_match
            .as_ref()
            .is_some_and(|m| m.parental_ui_exercised),
        "headless diagnostics cannot attest parental UI"
    );
    Ok(())
}

pub(super) fn create(report: &RendezvousDiagnosticReport, dir: &Path, name: &str) -> Result<File> {
    validate_dir(report, dir)?;
    let path = dir.join(name);
    report.validate_boundary(&path)?;
    fs::create_dir_all(dir)?;
    File::create_new(&path).with_context(|| format!("create {}", path.display()))
}

pub(super) fn check_exits(report: &RendezvousDiagnosticReport) -> Result<()> {
    let [a, b] = report.pre_exits.as_slice() else {
        bail!("missing preflight exit pair")
    };
    ensure!(
        report.post_exits.len() == 2 && a.host != b.host && a.public_ipv4 != b.public_ipv4,
        "missing or shared VPN exit"
    );
    for before in [a, b] {
        ensure!(
            before.verified_distinct_from_wan
                && before.public_ipv4 != report.home_wan_ipv4
                && report
                    .post_exits
                    .iter()
                    .any(|after| after.verified_distinct_from_wan
                        && after.host == before.host
                        && after.profile == before.profile
                        && after.namespace == before.namespace
                        && after.public_ipv4 == before.public_ipv4),
            "{} VPN exit changed or unverified",
            before.host
        );
    }
    Ok(())
}

/// The output path is the report file, never a release evidence directory.
pub fn write_diagnostic_report(
    report: &RendezvousDiagnosticReport,
    output_path: &Path,
    settings: Option<&super::super::RendezvousConfig>,
) -> Result<()> {
    report.validate_boundary(output_path)?;
    let dir = output_path.parent().context("missing run directory")?;
    validate_dir(report, dir)?;
    ensure!(
        output_path == dir.join(REPORT),
        "unexpected diagnostic filename"
    );
    if report.status == "pass" {
        let artifacts = report
            .artifacts
            .as_ref()
            .context("missing staging evidence")?;
        ensure!(
            report.failure_reason.is_none()
                && report.exits_distinct
                && artifacts.hosts_match
                && artifacts.binary_sha256.is_empty() == report.full_match.is_none(),
            "unverified run"
        );
        let settings = settings.context("missing deployment for pass report")?;
        matrix::validate(report, settings)?;
        check_exits(report)?;
        if let Some(game) = &report.full_match {
            ensure!(
                game.discovery_join_verified
                    && game.hashes_match
                    && game.committed_turn_count > 0
                    && game.server_reservations_correlated
                    && game.server_circuits_correlated
                    && game.host_journal_path
                        == dir.join(format!("{}_journal.jsonl", settings.local_host))
                    && game.joiner_journal_path
                        == dir.join(format!("{}_journal.jsonl", settings.remote_host))
                    && game.dcutr_upgraded == game.dcutr_observed_addr.is_some(),
                "incomplete match evidence"
            );
            check_saved_match(&report.run_id, game)?;
        }
    }
    let bytes = serde_json::to_vec_pretty(report)?;
    create(report, dir, REPORT)?.write_all(&bytes)?;
    Ok(())
}

pub(super) fn collect(
    workspace: &Workspace<'_>,
    dir: &Path,
    report: &RendezvousDiagnosticReport,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    let endpoint = workspace.endpoint;
    let fatal = format!("{}/fatal", workspace.root);
    let check = endpoint.request(
        Path::new("find"),
        vec![
            fatal.clone(),
            "-maxdepth".into(),
            "0".into(),
            "-type".into(),
            "d".into(),
            "-empty".into(),
            "-print".into(),
        ],
        15,
    )?;
    ensure!(
        endpoint.capture(check, cancel)?.trim_end() == fatal,
        "{} fatal report directory missing or nonempty",
        endpoint.exit.host
    );
    let mut cat = endpoint.request(
        Path::new("cat"),
        vec![format!("{}/match.jsonl", workspace.root)],
        15,
    )?;
    cat.max_output_bytes = 16 * 1024 * 1024;
    let name = format!("{}_journal.jsonl", endpoint.exit.host);
    let mut file = create(report, dir, &name)?;
    let mut written = Ok(());
    endpoint.execute(cat, cancel, |event| {
        if let fleetix::network_exec::DaemonEvent::Stdout { chunk } = event
            && written.is_ok()
        {
            written = file.write_all(chunk.as_bytes());
        }
    })?;
    written?;
    Ok(dir.join(name))
}

#[derive(Deserialize, PartialEq)]
struct Anchor {
    index: u32,
    chain_hash: [u8; 32],
    position: Option<Position>,
}

#[derive(Deserialize, PartialEq)]
struct Position {
    battle: u32,
    round: u32,
    turn: u32,
}

#[derive(Deserialize, PartialEq)]
struct Key {
    run_id: u64,
    match_id: [u8; 16],
    session_epoch: u64,
}

#[derive(Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Record {
    Header {
        key: Key,
        match_id: String,
        anchor: Anchor,
        end: Anchor,
    },
    Turn {
        #[serde(flatten)]
        point: Anchor,
        previous_position: Option<Position>,
        checkpoint_hash: [u8; 32],
    },
    Completion {
        local_slot: u8,
        #[serde(flatten)]
        result: Completion,
    },
}

#[derive(Deserialize, PartialEq)]
pub(super) struct Completion {
    run_id: String,
    transport: String,
    session_epoch: u64,
    player_vp: [u8; 2],
    battle_final_turns: Vec<(u32, u32)>,
    pub match_id: String,
    pub winner_slot: u8,
    pub final_turn: u32,
    pub end_chain_hash: String,
    pub terminal_dag_hash: String,
    pub committed_turn_count: u32,
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn records(path: &Path) -> Result<impl Iterator<Item = Result<Record>>> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular match journal"
    );
    Ok(BufReader::new(File::open(path)?)
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?)))
}

impl Completion {
    pub(super) fn check_outcomes(&self, outcomes: [Option<(u8, u8)>; 2]) -> Result<()> {
        let winner = (self.winner_slot, self.player_vp[self.winner_slot as usize]);
        ensure!(
            outcomes == [Some(winner); 2],
            "journal winner disagrees with GAME OVER"
        );
        Ok(())
    }
}

pub(super) fn compare(local: &Path, remote: &Path, run_id: &str) -> Result<Completion> {
    let mut a = records(local).context("Local journal")?;
    let mut b = records(remote).context("Remote journal")?;
    let mut matching_record = || -> Result<Record> {
        let record = a.next().context("incomplete Local journal")??;
        ensure!(
            record == b.next().context("incomplete Remote journal")??,
            "peer journal headers or retained turns disagree"
        );
        Ok(record)
    };
    let Record::Header {
        key,
        match_id,
        mut anchor,
        end,
    } = matching_record()?
    else {
        bail!("missing journal header");
    };
    // MatchJournal retains the last 256 turns, not necessarily the entire game.
    let retained = end.index.min(256);
    ensure!(
        retained > 0
            && anchor.index == end.index - retained
            && (anchor.index == 0) == anchor.position.is_none(),
        "invalid journal tail"
    );
    for _ in 0..retained {
        let Record::Turn {
            point,
            previous_position,
            ..
        } = matching_record()?
        else {
            bail!("missing retained turn");
        };
        ensure!(
            point.index == anchor.index + 1
                && previous_position == anchor.position
                && point.position.is_some()
                && point.position != previous_position,
            "missing or duplicate turn"
        );
        anchor = point;
    }
    ensure!(anchor == end, "journal lacks its terminal turn");
    let Record::Completion {
        local_slot: first,
        result: game,
    } = a.next().context("missing Local completion")??
    else {
        bail!("unexpected Local record after last turn");
    };
    let Record::Completion {
        local_slot: second,
        result: peer,
    } = b.next().context("missing Remote completion")??
    else {
        bail!("unexpected Remote record after last turn");
    };
    ensure!(
        a.next().is_none() && b.next().is_none(),
        "completion is not terminal"
    );
    ensure!(
        matches!((first, second), (0, 1) | (1, 0)),
        "not complementary player slots"
    );
    ensure!(game == peer, "peer completion hashes or outcomes disagree");
    ensure!(
        game.transport == "rendezvous" && game.run_id == run_id,
        "wrong transport or run in completion"
    );
    let position = end.position.context("empty journal")?;
    ensure!(
        game.match_id == match_id
            && key.match_id != [0; 16]
            && match_id == format!("{:032x}", u128::from_be_bytes(key.match_id))
            && game.session_epoch == key.session_epoch
            && game.winner_slot < 2
            && game.final_turn == position.turn
            && position.turn > 0
            && game.committed_turn_count == end.index
            && game.battle_final_turns.last() == Some(&(position.battle, position.turn))
            && game
                .battle_final_turns
                .iter()
                .map(|&(_, turn)| u64::from(turn))
                .sum::<u64>()
                == u64::from(end.index)
            && hex(&game.terminal_dag_hash, 64)
            && hex(&game.end_chain_hash, 64)
            && end.chain_hash.iter().enumerate().all(|(i, byte)| {
                u8::from_str_radix(&game.end_chain_hash[2 * i..2 * i + 2], 16) == Ok(*byte)
            }),
        "unbound terminal match checkpoint"
    );
    Ok(game)
}

fn check_saved_match(run_id: &str, game: &MatchEvidence) -> Result<()> {
    let saved = compare(&game.host_journal_path, &game.joiner_journal_path, run_id)?;
    ensure!(
        game.match_id == saved.match_id
            && game.winner_slot == saved.winner_slot
            && game.final_turn == saved.final_turn
            && game.committed_turn_count == saved.committed_turn_count
            && game.end_chain_hash == saved.end_chain_hash
            && game.terminal_dag_hash == saved.terminal_dag_hash,
        "report disagrees with saved journals"
    );
    Ok(())
}

#[derive(Default, serde::Serialize)]
struct Correlation {
    reservation_accepted: bool,
    circuit_accepted: bool,
    circuit_closed: bool,
}

fn correlate(lines: impl BufRead, host: &str, joiner: &str) -> Result<Correlation> {
    ensure!(
        !host.is_empty() && !joiner.is_empty() && host != joiner,
        "invalid relay peer pair"
    );
    let mut result = Correlation::default();
    for line in lines.lines() {
        let entry: Value = serde_json::from_str(&line?)?;
        let Some(message) = entry["MESSAGE"].as_str() else {
            continue;
        };
        // journalctl wraps the tracing-subscriber JSON in MESSAGE. Unstructured
        // service lifecycle messages are not evidence, even if they mention IDs.
        let Ok(payload) = serde_json::from_str::<Value>(message) else {
            continue;
        };
        let fields = &payload["fields"];
        let source = fields["src_peer_id"].as_str();
        let circuit = result.reservation_accepted
            && source == Some(joiner)
            && fields["dst_peer_id"].as_str() == Some(host);
        match fields["message"].as_str() {
            Some("relay reservation accepted") if source == Some(host) => {
                result.reservation_accepted = true
            }
            Some("relay circuit accepted") if circuit => result.circuit_accepted = true,
            Some("relay circuit closed") if circuit => result.circuit_closed = true,
            _ => {}
        }
    }
    Ok(result)
}

pub fn correlate_server_logs(
    unit: &str,
    run_dir: &Path,
    report: &mut RendezvousDiagnosticReport,
) -> Result<()> {
    validate_dir(report, run_dir)?;
    let game = report
        .full_match
        .as_mut()
        .context("missing match evidence")?;
    game.server_reservations_correlated = false;
    game.server_circuits_correlated = false;
    let output = Command::new("timeout")
        .args([
            "15s",
            "journalctl",
            "-u",
            unit,
            "--since",
            &report.timestamp_utc,
            "-o",
            "json",
            "--no-pager",
            "--output-fields=MESSAGE",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "Local journalctl failed: {}",
        output.status
    );
    let events = correlate(&output.stdout[..], &game.host_peer_id, &game.joiner_peer_id)?;
    game.server_reservations_correlated = events.reservation_accepted;
    game.server_circuits_correlated = events.circuit_accepted || events.circuit_closed;
    let summary = json!({"unit":unit, "since": report.timestamp_utc, "host_peer_id":game.host_peer_id,
        "joiner_peer_id":game.joiner_peer_id, "events":events});
    serde_json::to_writer_pretty(
        create(report, run_dir, "server_correlation.json")?,
        &summary,
    )?;
    ensure!(
        events.reservation_accepted,
        "Local journal lacks host reservation"
    );
    ensure!(
        events.circuit_accepted || events.circuit_closed,
        "Local journal lacks joiner-to-host circuit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn journal(slot: u8, change: impl FnOnce(&mut Value)) -> String {
        let mut game = json!({
            "kind":"completion", "match_id":"01".repeat(16), "session_epoch":7,
            "run_id":"42", "transport":"rendezvous", "local_slot":slot,
            "winner_slot":0, "player_vp":[7,3], "final_turn":3,
            "end_chain_hash":"ab".repeat(32), "terminal_dag_hash":"ef".repeat(32),
            "committed_turn_count":3, "battle_final_turns":[[1,3]]
        });
        change(&mut game);
        let position = |turn: u32| json!({"battle":1, "round":turn.div_ceil(2), "turn":turn});
        let chain = vec![
            if game["end_chain_hash"] == "cd".repeat(32) {
                0xcd
            } else {
                0xab
            };
            32
        ];
        let header = json!({"kind":"header", "match_id":game["match_id"],
            "key":{"match_id":vec![1;16], "session_epoch":7, "run_id":42},
            "anchor":{"index":0, "position":null, "chain_hash":vec![0;32]},
            "end":{"index":game["committed_turn_count"], "position":position(3), "chain_hash":chain}});
        let mut lines = vec![header.to_string()];
        for i in 1..=3 {
            lines.push(
                json!({"kind":"turn", "index":i, "position":position(i),
                "previous_position":(i > 1).then(|| position(i-1)),
                "chain_hash":if i == 3 { chain.clone() } else { vec![i;32] },
                "checkpoint_hash":vec![i+1;32]})
                .to_string(),
            );
        }
        lines.push(game.to_string());
        lines.join("\n") + "\n"
    }

    #[test]
    fn requires_bound_peer_completions_not_just_matching_game_over() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let check = || compare(&a, &b, "42");
        fs::write(&a, journal(0, |_| {})).unwrap();
        fs::write(&b, journal(1, |_| {})).unwrap();
        assert_eq!(check().unwrap().terminal_dag_hash, "ef".repeat(32));
        assert!(check().unwrap().check_outcomes([Some((1, 7)); 2]).is_err());
        for (field, bad) in [
            ("match_id", json!("02".repeat(16))),
            ("winner_slot", json!(1)),
            ("local_slot", json!(0)),
            ("final_turn", json!(2)),
            ("terminal_dag_hash", json!("ab".repeat(32))),
            ("terminal_dag_hash", Value::Null),
            ("end_chain_hash", json!("cd".repeat(32))),
            ("committed_turn_count", json!(2)),
        ] {
            fs::write(&b, journal(1, |g| g[field] = bad)).unwrap();
            assert!(check().is_err(), "{field}");
        }
        for (field, bad) in [
            ("transport", json!("steam")),
            ("committed_turn_count", json!(0)),
            ("run_id", json!("stale")),
            ("terminal_dag_hash", json!("")),
        ] {
            fs::write(&a, journal(0, |g| g[field] = bad.clone())).unwrap();
            fs::write(&b, journal(1, |g| g[field] = bad)).unwrap();
            assert!(check().is_err(), "{field}");
        }
        fs::write(&a, journal(0, |_| {})).unwrap();
        let valid = journal(1, |_| {});
        let mut records: Vec<Value> = valid
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let encode = |rows: &[Value]| {
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        records[1]["chain_hash"][0] = json!(17);
        fs::write(&b, encode(&records)).unwrap();
        assert!(check().is_err());
        records[1]["index"] = json!(2);
        fs::write(&b, encode(&records)).unwrap();
        records.last_mut().unwrap()["local_slot"] = json!(0);
        fs::write(&a, encode(&records)).unwrap();
        assert!(check().is_err());
        fs::write(&a, journal(0, |_| {})).unwrap();
        fs::write(&b, valid.lines().take(4).collect::<Vec<_>>().join("\n")).unwrap();
        assert!(check().is_err());
        fs::write(
            &b,
            valid
                .lines()
                .filter(|l| !l.contains("\"kind\":\"turn\""))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        assert!(check().is_err());
        fs::write(&b, format!("{valid}{valid}")).unwrap();
        assert!(check().is_err());
    }

    fn entry(message: &str, source: &str, destination: &str) -> String {
        let payload =
            json!({"fields":{"message":message, "src_peer_id":source, "dst_peer_id":destination}});
        format!("{}\n", json!({"MESSAGE":payload.to_string()}))
    }

    #[test]
    fn correlates_only_the_host_reservation_and_subsequent_joiner_circuit() {
        let reserved = entry("relay reservation accepted", "A", "");
        let accepted = entry("relay circuit accepted", "B", "A");
        let closed = entry("relay circuit closed", "B", "A");
        let paired = |lines: &str| {
            let result = correlate(lines.as_bytes(), "A", "B").unwrap();
            result.reservation_accepted && (result.circuit_accepted || result.circuit_closed)
        };
        assert!(paired(&format!("{reserved}{accepted}")));
        assert!(paired(&format!("{reserved}{closed}")));
        assert!(!paired(&reserved));
        assert!(!paired(&format!("{accepted}{reserved}")));
        assert!(!paired(&format!(
            "{}{accepted}",
            entry("relay reservation accepted", "AA", "")
        )));
        for (source, dest) in [("A", "B"), ("other", "A"), ("B", "other")] {
            assert!(!paired(&format!(
                "{reserved}{}",
                entry("relay circuit accepted", source, dest)
            )));
        }
        assert!(!paired(&format!(
            "{reserved}{}",
            entry("relay circuit denied", "B", "A")
        )));
    }

    fn report() -> RendezvousDiagnosticReport {
        serde_json::from_value(json!({
            "schema":RendezvousDiagnosticReport::SCHEMA, "evidence_class":"vpn_diagnostic",
            "satisfies_independent_residential_gate":false, "run_id":"42",
            "timestamp_utc":"2026-01-01T00:00:00Z", "status":"fail", "failure_reason":"preflight",
            "home_wan_ipv4":"1.1.1.1", "pre_exits":[], "post_exits":[], "exits_distinct":false,
            "probe_matrix":[], "probe_passes":0, "probe_total":0
        }))
        .unwrap()
    }

    // Both cwd and signal dispositions are process-wide. Exercise the real
    // entry points without modifying either for another test thread.
    fn in_project(test: impl FnOnce()) {
        const CHILD: &str = "FRAGPIPE_RENDEZVOUS_TEST_PROJECT";
        if std::env::var_os(CHILD).is_some() {
            test();
            return;
        }
        let project = tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .current_dir(project.path())
            .env(CHILD, "1")
            .args(["--exact", std::thread::current().name().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    #[test]
    fn cancellation_prevents_post_run_network_commands() {
        use super::super::{Cancellation, SIGHUP, SIGINT, SIGTERM, recheck};
        in_project(|| {
            for signal in [SIGHUP, SIGINT, SIGTERM] {
                let cancel = Cancellation::install().unwrap();
                signal_hook::low_level::raise(signal).unwrap();
                let mut report = report();
                report.exits_distinct = true;
                let result = recheck(&mut report, &cancel, |_, _| {
                    panic!("post-cancel VPN operation")
                });
                assert!(result.is_err());
                assert!(!report.exits_distinct);
            }
        });
    }

    #[test]
    fn diagnostic_writer_rejects_misdirection_overwrites_and_gate_promotion() {
        in_project(|| {
            let root = std::env::current_dir().unwrap();
            let run = Path::new("logs/fragpipe/rendezvous-1v1/run-01");
            let mut report = report();
            for wrong in [
                root.join("dist/evidence").join(run).join(REPORT),
                root.join(REPORT),
                root.join(run).join("other.json"),
            ] {
                assert!(write_diagnostic_report(&report, &wrong, None).is_err());
                assert!(!wrong.exists());
            }
            let path = root.join(run).join(REPORT);
            report.satisfies_independent_residential_gate = true;
            assert!(write_diagnostic_report(&report, &path, None).is_err());
            assert!(!path.exists());
            report.satisfies_independent_residential_gate = false;
            write_diagnostic_report(&report, &path, None).unwrap();
            let json: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(json["evidence_class"], "vpn_diagnostic");
            assert_eq!(json["satisfies_independent_residential_gate"], false);
            assert!(write_diagnostic_report(&report, &path, None).is_err());
        });
    }

    #[cfg(unix)]
    #[test]
    fn sidecars_cannot_follow_links_into_release_evidence() {
        use std::os::unix::fs::symlink;
        in_project(|| {
            let dir = Path::new("logs/fragpipe/rendezvous-1v1/run-03");
            let protected = std::env::current_dir().unwrap().join("dist/evidence");
            fs::create_dir_all(&protected).unwrap();
            fs::create_dir_all(dir.parent().unwrap()).unwrap();
            symlink(&protected, dir).unwrap();
            assert!(create(&report(), dir, "local.log").is_err());
            assert!(write_diagnostic_report(&report(), &dir.join(REPORT), None).is_err());
            assert!(!protected.join("local.log").exists());
            assert!(!protected.join(REPORT).exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn cannot_write_through_an_external_release_evidence_destination() {
        in_project(|| {
            let external = tempdir().unwrap();
            fs::create_dir("dist").unwrap();
            std::os::unix::fs::symlink(external.path(), "dist/evidence").unwrap();
            let dir = external.path().join("logs/fragpipe/rendezvous-1v1/run-01");
            assert!(create(&report(), &dir, "remote.log").is_err());
            assert!(write_diagnostic_report(&report(), &dir.join(REPORT), None).is_err());
            assert!(!dir.exists());
        });
    }

    #[test]
    fn saved_journals_must_still_support_the_reported_hashes() {
        let root = tempdir().unwrap();
        let dir = root.path();
        let a = dir.join("local_journal.jsonl");
        let b = dir.join("remote_journal.jsonl");
        let mut game: MatchEvidence = serde_json::from_value(json!({
            "discovery_namespace":"diag.vpn.42.match", "bootstrap_transport":"tcp",
            "host_peer_id":"A", "joiner_peer_id":"B", "host_relay_reserved_addr":"relay",
            "discovery_join_verified":true, "host_journal_path":a, "joiner_journal_path":b,
            "match_id":"01".repeat(16), "winner_slot":0, "final_turn":3,
            "end_chain_hash":"ab".repeat(32), "terminal_dag_hash":"ef".repeat(32),
            "committed_turn_count":3, "hashes_match":true, "dcutr_upgraded":false,
            "server_reservations_correlated":true, "server_circuits_correlated":true,
            "parental_ui_exercised":false
        }))
        .unwrap();
        fs::write(&a, journal(0, |_| {})).unwrap();
        assert!(check_saved_match("42", &game).is_err());
        fs::write(&b, journal(1, |_| {})).unwrap();
        check_saved_match("42", &game).unwrap();
        game.end_chain_hash.clear();
        game.terminal_dag_hash.clear();
        assert!(check_saved_match("42", &game).is_err());
    }

    #[test]
    fn post_run_requires_the_same_distinct_verified_exits() {
        let mut report = report();
        let exits = json!([
            {"host":"local", "profile":"first", "namespace":"vpn-first", "public_ipv4":"8.8.8.8",
                "dns_resolved_ipv4":["1.1.1.1"], "verified_distinct_from_wan":true},
            {"host":"remote", "profile":"second", "namespace":"vpn-second", "public_ipv4":"9.9.9.9",
                "dns_resolved_ipv4":["1.1.1.1"], "verified_distinct_from_wan":true}
        ]);
        report.pre_exits = serde_json::from_value(exits.clone()).unwrap();
        assert!(check_exits(&report).is_err());
        report.post_exits = serde_json::from_value(exits).unwrap();
        check_exits(&report).unwrap();
        report.post_exits[1].public_ipv4 = "8.8.8.8".into();
        assert!(check_exits(&report).is_err());
        report.post_exits[1].public_ipv4 = "1.1.1.1".into();
        assert!(check_exits(&report).is_err());
    }
}
