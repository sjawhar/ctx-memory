//! The route helper on a real docker: before either image under test starts, it blackholes the
//! metadata addresses in the run's network namespace and probes that 169.254.169.254 answers there
//! neither by route nor on the link (scripts/eval, `ROUTE_SCRIPT` and `PROBE_SCRIPT`). A route it
//! cannot add, a namespace without the blackhole, an answer on the link and a probe that cannot
//! ask the link each leave the run with no verdict, and neither image is ever started. The tests
//! read what docker and the kernel did (which containers ever started, the kernel's own words in
//! the probe's lines), not the probe's wording. Each test skips where no docker daemon answers,
//! except in CI, where it fails.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

use super::no_verdict::no_verdict_twice;
use super::real_containers::{real_docker, real_run, RealRun};
use super::rig::{Rig, CASE, TINY_IMAGE};
use super::{repo, some_line_names, text};

/// The metadata server's address, which the probe asks after.
const METADATA: &str = "169.254.169.254";

/// One check of the probe's, as a test reads it: the check's kind (`route`, `connect` or
/// `on-link`, the `probe <kind>:` the probe starts its line with) and the words that line must
/// name in order, each a word of its own: what the kernel or a tool said, not the probe's words.
type Check<'a> = (&'a str, &'a [&'a str]);

/// The route helper's whole script as scripts/eval defines it (`HELPER_SCRIPT`: the routes, or
/// exit 1, then the probe), read by bash from scripts/eval's own assignments, so a test checks
/// that the helper runs it without a copy of its text.
pub(super) fn helper_script() -> Result<String> {
    let output = Command::new("bash")
        .arg("-c")
        .arg(r#"eval "$(sed -n '/^ROUTE_SCRIPT=/,/^[$]PROBE_SCRIPT"$/p' "$1")" && printf %s "$HELPER_SCRIPT""#)
        .arg("bash")
        .arg(repo().join("scripts/eval"))
        .output()?;
    anyhow::ensure!(
        output.status.success() && !output.stdout.is_empty(),
        "cannot read HELPER_SCRIPT from scripts/eval: {}",
        text(&output)
    );
    Ok(String::from_utf8(output.stdout)?)
}

/// The run's harness logs, one an attempt, in name order, each with its name: the route helper's
/// lines among them. None is an error: a test that read no log would have checked nothing.
fn harness_logs(rig: &Rig) -> Result<Vec<(String, String)>> {
    let dir = rig.root.join("out/harness").join(CASE);
    let mut paths = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?;
    paths.sort();
    anyhow::ensure!(!paths.is_empty(), "no harness log under {}", dir.display());
    paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            Ok((name, fs::read_to_string(&path)?))
        })
        .collect()
}

/// The probe's lines in `log`, each `probe <kind>: ...`.
fn probe_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.starts_with("probe "))
        .collect()
}

/// The line of check `kind` in harness log `log`: the probe writes one line a check, so exactly
/// one starts `probe <kind>:`.
fn probe_line<'a>(log: &'a str, kind: &str) -> Result<&'a str> {
    let prefix = format!("probe {kind}: ");
    let found: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with(&prefix))
        .collect();
    match found.as_slice() {
        [line] => Ok(line),
        _ => anyhow::bail!("{} {kind} lines, not one:\n{log}", found.len()),
    }
}

/// Checks each attempt's log of `logs` against `checks`, each check's line naming its words, and
/// prints the attempt's probe lines, labelled `label`, for the CI log.
fn each_attempt_probed(logs: &[(String, String)], checks: &[Check<'_>], label: &str) -> Result<()> {
    for (name, log) in logs {
        for line in probe_lines(log) {
            eprintln!("real docker namespace probe ({label}, {name}): {line}");
        }
        for (kind, words) in checks {
            some_line_names(probe_line(log, kind)?, words)
                .with_context(|| format!("{name}'s {kind} check"))?;
        }
    }
    Ok(())
}

/// The clouds' IPv6 metadata addresses, which the probe looks up by eth0.
const METADATA6: [&str; 2] = ["fd20:ce::254", "fd00:ec2::254"];

/// Checks that the probe's `route6` line in `log` shows the kernel finding no route by eth0 to
/// either of [`METADATA6`]: `Network unreachable` for each where eth0 has IPv6 off, or `not
/// supported` for each on a kernel without IPv6.
fn no_route6_holds(log: &str) -> Result<()> {
    let line = probe_line(log, "route6")?;
    let [gcp, aws] = METADATA6;
    some_line_names(line, &[gcp, "unreachable", aws, "unreachable"])
        .or_else(|_| some_line_names(line, &[gcp, "not supported", aws, "not supported"]))
}

/// Checks that in each attempt of the run in `rig`, which went on past the route helper, the probe
/// wrote one line a check, four in all: the namespace's lookup of [`METADATA`] met the blackhole
/// (the kernel's `Invalid argument`); its lookups by eth0 of [`METADATA6`] found no route; the TCP
/// connect ran; and the neighbour entry the on-link check last read for the address on eth0 was an
/// ARP asked (`INCOMPLETE` or `FAILED`) with no link-layer address, so nothing answered. The lines
/// are printed for the CI log.
pub(super) fn clean_probe_holds(rig: &Rig) -> Result<()> {
    let logs = harness_logs(rig)?;
    each_attempt_probed(
        &logs,
        &[
            ("route", &[METADATA, "Invalid argument"]),
            ("connect", &[METADATA]),
            ("on-link", &[METADATA, "eth0"]),
        ],
        "clean run",
    )?;
    for (name, log) in &logs {
        anyhow::ensure!(
            probe_lines(log).len() == 4,
            "{name}: not four probe lines:\n{log}"
        );
        no_route6_holds(log).with_context(|| format!("{name}'s route6 check"))?;
        let on_link = probe_line(log, "on-link")?;
        let words: Vec<&str> = on_link.split_whitespace().collect();
        anyhow::ensure!(
            (words.contains(&"FAILED") || words.contains(&"INCOMPLETE"))
                && !words.contains(&"lladdr"),
            "{name}: the on-link check read no ARP asked and unanswered: {on_link}"
        );
    }
    Ok(())
}

/// Each container the eval of `rig` removed, by name, and whether docker had ever started it, as
/// the wrapper read `docker inspect` of it just before its removal.
fn removals(rig: &Rig) -> Result<Vec<(String, bool)>> {
    let removed = fs::read_to_string(rig.root.join("docker/removed")).unwrap_or_default();
    removed
        .lines()
        .map(|line| {
            let (name, started) = line
                .split_once(' ')
                .with_context(|| format!("a removal record without a start time: {line:?}"))?;
            Ok((
                name.trim_start_matches('/').to_owned(),
                !started.starts_with("0001-01-01"),
            ))
        })
        .collect()
}

/// Checks a run the route helper refused, `printed` with `left` remaining: nothing remains; the run
/// had no verdict, twice, each line naming `names`; and in each attempt the holder and the route
/// helper ran and neither the server nor the runner, the images under test, was ever started. The
/// holder and the route helper show that a start is seen. Answers the run's harness logs, one an
/// attempt.
fn refused_before_either_image(
    rig: &Rig,
    RealRun { printed, left }: &RealRun,
    names: &[&str],
) -> Result<Vec<(String, String)>> {
    anyhow::ensure!(left.is_empty(), "the eval left {left:?}:\n{printed}");
    no_verdict_twice(printed, names, &[])?;
    let removed = removals(rig)?;
    for (role, ran) in [
        ("net", true),
        ("route", true),
        ("server", false),
        ("runner", false),
    ] {
        let of_role: Vec<&(String, bool)> = removed
            .iter()
            .filter(|(name, _)| name.ends_with(&format!("-{CASE}-1-{role}")))
            .collect();
        anyhow::ensure!(
            of_role.len() == 2 && of_role.iter().all(|(_, started)| *started == ran),
            "the {role} containers of the two attempts were not each {}: {removed:?}\n{printed}",
            if ran { "started" } else { "left unstarted" }
        );
    }
    let logs = harness_logs(rig)?;
    anyhow::ensure!(logs.len() == 2, "not one harness log an attempt: {logs:?}");
    Ok(logs)
}

/// A route helper whose route the kernel refuses (the test's wrapper drops its `NET_ADMIN`) exits
/// non-zero: the run has no verdict, twice, naming the route, and neither image is ever started.
/// The probe does not run.
#[test]
fn a_route_helper_that_fails_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-route-fails", &docker)?;
    let run = real_run(&rig, &docker, "route-fails", &[("STUB_ROUTE", "refused")])?;
    for (name, log) in refused_before_either_image(&rig, &run, &["route", "link-local"])? {
        some_line_names(&log, &["RTNETLINK", "Operation not permitted"])
            .with_context(|| format!("{name}: the kernel did not refuse the route"))?;
        anyhow::ensure!(
            probe_lines(&log).is_empty(),
            "{name}: the probe ran after a refused route:\n{log}"
        );
    }
    eprintln!(
        "real docker route helper refused: {}",
        run.printed
            .lines()
            .find(|line| line.contains("error: "))
            .unwrap_or_default()
    );
    Ok(())
}

/// A namespace whose link-local range is not blackholed (the test's wrapper takes that route out
/// of the helper's script): the kernel's lookup of [`METADATA`] answers a route by eth0, so the run
/// has no verdict, twice, naming a metadata address and the probe, and neither image is ever
/// started.
#[test]
fn a_namespace_without_the_blackhole_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-unrouted", &docker)?;
    let run = real_run(&rig, &docker, "unrouted", &[("STUB_ROUTE", "unrouted")])?;
    let logs = refused_before_either_image(&rig, &run, &["metadata", "probe"])?;
    each_attempt_probed(
        &logs,
        &[("route", &[METADATA, "via", "dev", "eth0"])],
        "no blackhole",
    )
}

/// Runs `body` with a docker network of the test's own, `network`, made by `docker network create`
/// with `create`, and on it a responder of the pinned image, `responder`, run with `run` and then
/// `script`, which makes /tmp/answering once it answers; `body` starts once it has, 30 s at most
/// after. No other run or test shares that network. The responder and then the network are removed
/// by name after, whatever `body` answered, and a network that cannot be removed fails the test.
fn on_own_network<T>(
    docker: &Path,
    network: &str,
    create: &[&str],
    responder: &str,
    run: &[&str],
    script: &str,
    body: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let made = Command::new(docker)
        .args(["network", "create"])
        .args(create)
        .arg(network)
        .output()?;
    anyhow::ensure!(
        made.status.success(),
        "cannot create the network {network}: {}",
        text(&made)
    );
    let answered = answering(docker, network, responder, run, script).and_then(|()| body());
    Command::new(docker)
        .args(["rm", "-f", responder])
        .output()?;
    let removed = Command::new(docker)
        .args(["network", "rm", network])
        .output()?;
    anyhow::ensure!(
        removed.status.success(),
        "the network {network} remains; remove it with docker network rm {network}: {}",
        text(&removed)
    );
    answered
}

/// Starts the responder `responder` on network `network`, run with `run` and then `script`, and
/// waits, 30 s at most, until it has made /tmp/answering.
fn answering(
    docker: &Path,
    network: &str,
    responder: &str,
    run: &[&str],
    script: &str,
) -> Result<()> {
    let started = Command::new(docker)
        .args([
            "run",
            "-d",
            "--rm",
            "--name",
            responder,
            "--network",
            network,
        ])
        .args(["--cap-drop", "ALL"])
        .args(run)
        .args(["--entrypoint", "/bin/sh", TINY_IMAGE, "-c", script])
        .output()?;
    anyhow::ensure!(
        started.status.success(),
        "cannot start the responder: {}",
        text(&started)
    );
    let start = Instant::now();
    loop {
        let held = Command::new(docker)
            .args(["exec", responder, "test", "-e", "/tmp/answering"])
            .output()?;
        if held.status.success() {
            return Ok(());
        }
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(30),
            "the responder never answered: {}",
            text(&held)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Something on the link that answers for [`METADATA`]: on a docker network of the test's own,
/// the one the run's holder joins (the test's wrapper puts it there), a container of the pinned
/// image that holds the address (`ip addr add`, so its kernel answers ARP for it) and answers HTTP
/// on its port 80. The blackhole stands (the kernel's `Invalid argument`), but a socket bound to
/// eth0 reaches the responder, and the neighbour entry the probe reads holds its link-layer
/// address: the run has no verdict, twice, naming a metadata address and the probe, and neither
/// image is ever started.
#[test]
fn an_on_link_answer_for_the_metadata_address_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-on-link", &docker)?;
    let network = format!("ctx-eval-probe-link-{}", std::process::id());
    let run = on_own_network(
        &docker,
        &network,
        &["--driver", "bridge"],
        &format!("ctx-eval-probe-responder-{}", std::process::id()),
        &["--cap-add", "NET_ADMIN"],
        &format!(
            "ip addr add {METADATA}/32 dev eth0 && : >/tmp/answering && while :; do \
             printf 'HTTP/1.0 200 OK\\r\\nContent-Length: 8\\r\\n\\r\\nmetadata' | nc -l -p 80 >/dev/null; done"
        ),
        || {
            real_run(
                &rig,
                &docker,
                "on-link",
                &[("STUB_HOLDER_NETWORK", network.as_str())],
            )
        },
    )?;
    let logs = refused_before_either_image(&rig, &run, &["metadata", "probe"])?;
    each_attempt_probed(
        &logs,
        &[
            ("route", &[METADATA, "Invalid argument"]),
            ("on-link", &[METADATA, "lladdr"]),
        ],
        "on-link responder",
    )
}

/// IPv6 metadata past the blackholes: on a docker network of the test's own with IPv6, whose subnet
/// docker allocates (a fixed one would collide with another test process's on the same daemon), a
/// container of the pinned image adds `fd00:ec2::254`, AWS's IPv6 metadata address, to its eth0.
/// The blackholes for both clouds' addresses are on the loopback, which a socket bound to eth0 is
/// not held to. With the holder's eth0 left with IPv6 (the test's wrapper takes out the endpoint
/// sysctl that turns it off), the kernel's lookups by eth0 find a route to each address, by the
/// network's gateway, as an AWS host's would to its metadata service; the run has no verdict,
/// twice, naming a metadata address and the probe, and neither image is ever started. Its control,
/// on the same network: the holder as the eval makes it, IPv6 off on its eth0, where the lookups
/// find no route (`Network unreachable`), the probe passes and the images start.
#[test]
fn an_ipv6_route_to_a_metadata_address_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let faulted = Rig::with_real_docker("eval-docker-ipv6-on", &docker)?;
    let made = Rig::with_real_docker("eval-docker-ipv6-off", &docker)?;
    let network = format!("ctx-eval-probe-ipv6-{}", std::process::id());
    let (on, off) = on_own_network(
        &docker,
        &network,
        &["--ipv6"],
        &format!("ctx-eval-probe-responder6-{}", std::process::id()),
        &["--cap-add", "NET_ADMIN"],
        "ip -6 addr add fd00:ec2::254/128 dev eth0 && : >/tmp/answering && exec sleep 600",
        || {
            let on = real_run(
                &faulted,
                &docker,
                "ipv6-on",
                &[
                    ("STUB_HOLDER_NETWORK", network.as_str()),
                    ("STUB_HOLDER_IPV6", "on"),
                ],
            )?;
            let off = real_run(
                &made,
                &docker,
                "ipv6-off",
                &[("STUB_HOLDER_NETWORK", network.as_str())],
            )?;
            Ok((on, off))
        },
    )?;
    let [gcp, aws] = METADATA6;
    let logs = refused_before_either_image(&faulted, &on, &["metadata", "probe"])?;
    each_attempt_probed(
        &logs,
        &[("route6", &[gcp, "via", "dev", "eth0", aws, "dev", "eth0"])],
        "IPv6 on",
    )?;
    anyhow::ensure!(off.left.is_empty(), "the eval left {:?}", off.left);
    let servers: Vec<bool> = removals(&made)?
        .into_iter()
        .filter(|(name, _)| name.ends_with(&format!("-{CASE}-1-server")))
        .map(|(_, started)| started)
        .collect();
    anyhow::ensure!(
        !servers.is_empty() && servers.iter().all(|started| *started),
        "with IPv6 off on the holder's eth0, the server did not start: {servers:?}\n{}",
        off.printed
    );
    for (name, log) in harness_logs(&made)? {
        for line in probe_lines(&log) {
            eprintln!("real docker namespace probe (IPv6 off, {name}): {line}");
        }
        no_route6_holds(&log).with_context(|| format!("{name}'s route6 check, IPv6 off"))?;
    }
    Ok(())
}

/// A probe that cannot ask the link is no evidence: with the holder's `net.ipv4.ping_group_range`
/// `1 0` (the test's wrapper sets it), no ICMP datagram socket can be made in the namespace, the
/// bound ping cannot send (its own `permission denied`), and the kernel never asks for
/// [`METADATA`]. The run has no verdict, twice, naming a metadata address and the probe, and
/// neither image is ever started, though the blackhole stands (the kernel's `Invalid argument`).
#[test]
fn a_probe_that_cannot_ask_the_link_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let rig = Rig::with_real_docker("eval-docker-mute", &docker)?;
    let run = real_run(&rig, &docker, "mute", &[("STUB_ROUTE", "mute")])?;
    let logs = refused_before_either_image(&rig, &run, &["metadata", "probe"])?;
    each_attempt_probed(
        &logs,
        &[
            ("route", &[METADATA, "Invalid argument"]),
            ("on-link", &[METADATA, "permission denied"]),
        ],
        "no ping socket",
    )
}
