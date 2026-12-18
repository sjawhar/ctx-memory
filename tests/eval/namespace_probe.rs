//! The route helper on a real docker: before either image under test starts, it blackholes the
//! metadata addresses in the run's network namespace and probes that 169.254.169.254 answers there
//! neither by route nor on the link (scripts/eval, `ROUTE_SCRIPT` and `PROBE_SCRIPT`). A route it
//! cannot add, a namespace without the blackhole, an answer on the link and a probe that cannot
//! ask the link each leave the run with no verdict, and neither image is ever started. Each test
//! skips where no docker daemon answers, except in CI, where it fails.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

use super::no_verdict::no_verdict_twice;
use super::real_containers::{real_docker, real_run, RealRun};
use super::rig::{Rig, CASE, TINY_IMAGE};
use super::text;

/// The metadata server's address, which the probe asks after.
const METADATA: &str = "169.254.169.254";

/// The script the route helper runs in a run's network namespace, as scripts/eval's
/// `ROUTE_SCRIPT`: the link-local range and the clouds' IPv6 metadata addresses blackholed, the
/// IPv6 ones where the kernel has IPv6.
const ROUTE_SCRIPT: &str =
    "ip route add blackhole 169.254.0.0/16 && { [ ! -d /proc/sys/net/ipv6 ] || \
    { ip -6 route add blackhole fd00:ec2::254 && ip -6 route add blackhole fd20:ce::254; }; }";

/// The probe the route helper runs once its routes are in, as scripts/eval's `PROBE_SCRIPT`:
/// whether [`METADATA`] answers in the namespace by route (the lookup must meet the blackhole, a
/// TCP connect get no answer) or on the link (while a ping bound to eth0 runs, the neighbour entry
/// must show an ARP asked and never answered), a line each, exiting 4 on an answer or on a check
/// that cannot tell.
const PROBE_SCRIPT: &str = r#"set -f
m=169.254.169.254 refused=
said() { echo "probe $*"; }
if found="$(ip route get $m 2>&1)"; then
    said route: $m has a route: $found
    refused=1
else
    case "$found" in
    *"Invalid argument"*) said route: $m blackholed: $found ;;
    *) said route: cannot tell: $found && refused=1 ;;
    esac
fi
if nc -z -w 3 $m 80 2>/dev/null; then
    said connect: $m:80 answered by route
    refused=1
else
    said connect: no answer from $m:80 by route
fi
{ ping -I eth0 -c 1 -W 4 $m >/tmp/ping.out 2>&1; echo $? >/tmp/ping.exit; } &
asked="" answered=""
while :; do
    n="$(ip neigh show $m dev eth0 2>&1)"
    case "$n" in
    *lladdr*) answered="$n" ;;
    *INCOMPLETE* | *FAILED*) asked="$n" ;;
    esac
    [ ! -e /tmp/ping.exit ] || break
    sleep 0.1
done
if [ "$(cat /tmp/ping.exit)" = 0 ]; then
    said on-link: $m answered a ping bound to eth0
    refused=1
elif [ -n "$answered" ]; then
    said on-link: $m answered ARP on eth0: $answered
    refused=1
elif [ -n "$asked" ]; then
    said on-link: no answer from $m on eth0: $asked
else
    said on-link: cannot tell, as eth0 never asked for $m: ping: "$(tr -s "\n" " " </tmp/ping.out)"
    refused=1
fi
[ -z "$refused" ] || exit 4"#;

/// The route helper's whole script: [`ROUTE_SCRIPT`], exiting 1 if a route cannot be added, then
/// [`PROBE_SCRIPT`].
pub(super) fn helper_script() -> String {
    format!("{ROUTE_SCRIPT} || exit 1\n{PROBE_SCRIPT}")
}

/// Docker's default bridge, which every run's holder joins. The test that plants an answer for
/// [`METADATA`] on it holds it alone ([`bridge_alone`]); each other real-docker test shares it, so
/// no run that must pass the probe meets that answer.
static BRIDGE: RwLock<()> = RwLock::new(());

/// A share of docker's default bridge: no answer for [`METADATA`] is planted on it while held.
pub(super) fn bridge_shared() -> RwLockReadGuard<'static, ()> {
    BRIDGE.read().unwrap_or_else(PoisonError::into_inner)
}

/// Docker's default bridge, held by one test alone.
fn bridge_alone() -> RwLockWriteGuard<'static, ()> {
    BRIDGE.write().unwrap_or_else(PoisonError::into_inner)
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

/// The probe's lines in `logs`, each `probe <check>: ...`.
fn probe_lines(logs: &str) -> Vec<&str> {
    logs.lines()
        .filter(|line| line.starts_with("probe "))
        .collect()
}

/// Checks that in each attempt of the run in `rig` the route helper's probe, which passed, printed
/// one line a check and each said no answer: the lookup of [`METADATA`] met the blackhole, a TCP
/// connect to its port 80 got no answer, and nothing on eth0 answered the ARP a socket bound there
/// made the kernel send (the neighbour entry last read INCOMPLETE or FAILED). The lines are printed
/// for the CI log.
pub(super) fn clean_probe_holds(rig: &Rig) -> Result<()> {
    let starts = [
        format!("probe route: {METADATA} blackholed: "),
        format!("probe connect: no answer from {METADATA}:80 by route"),
        format!("probe on-link: no answer from {METADATA} on eth0: "),
    ];
    for (name, log) in harness_logs(rig)? {
        let lines = probe_lines(&log);
        anyhow::ensure!(
            lines.len() == starts.len()
                && lines
                    .iter()
                    .zip(&starts)
                    .all(|(line, start)| line.starts_with(start.as_str()))
                && lines.last().is_some_and(|line| {
                    line.ends_with(" FAILED") || line.ends_with(" INCOMPLETE")
                }),
            "{name}'s probe lines are not {starts:?}, the last ending in an unanswered ARP:\n{log}"
        );
        for line in lines {
            eprintln!("real docker namespace probe (clean run, {name}): {line}");
        }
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

/// Checks that each attempt's harness log of `logs` holds a probe line starting with each of
/// `starts`, and prints its probe lines, labelled `label`, for the CI log.
fn each_attempt_probed(logs: &[(String, String)], starts: &[String], label: &str) -> Result<()> {
    for (name, log) in logs {
        let lines = probe_lines(log);
        for start in starts {
            anyhow::ensure!(
                lines.iter().any(|line| line.starts_with(start.as_str())),
                "{name} has no probe line {start:?}:\n{log}"
            );
        }
        for line in lines {
            eprintln!("real docker namespace probe ({label}, {name}): {line}");
        }
    }
    Ok(())
}

/// A route helper whose route the kernel refuses (the test's wrapper drops its `NET_ADMIN`) exits
/// non-zero: the run has no verdict, twice, naming the route, and neither image is ever started.
/// The probe does not run.
#[test]
fn a_route_helper_that_fails_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let _bridge = bridge_shared();
    let rig = Rig::with_real_docker("eval-docker-route-fails", &docker)?;
    let run = real_run(&rig, &docker, "route-fails", &[("STUB_ROUTE", "refused")])?;
    for (name, log) in refused_before_either_image(&rig, &run, &["route", "link-local"])? {
        anyhow::ensure!(
            log.lines()
                .any(|line| line.ends_with("RTNETLINK answers: Operation not permitted")),
            "{name}: the kernel did not refuse the route:\n{log}"
        );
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
/// of the helper's script): the probe finds a route to [`METADATA`], so the run has no verdict,
/// twice, naming the address, and neither image is ever started.
#[test]
fn a_namespace_without_the_blackhole_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let _bridge = bridge_shared();
    let rig = Rig::with_real_docker("eval-docker-unrouted", &docker)?;
    let run = real_run(&rig, &docker, "unrouted", &[("STUB_ROUTE", "unrouted")])?;
    let logs = refused_before_either_image(&rig, &run, &[METADATA, "probe"])?;
    each_attempt_probed(
        &logs,
        &[format!("probe route: {METADATA} has a route: ")],
        "no blackhole",
    )
}

/// Something on the link that answers for [`METADATA`]: a container of the pinned image on
/// docker's default bridge that holds the address (`ip addr add`, so its kernel answers ARP for
/// it) and answers HTTP on its port 80. The blackhole stands, so by route nothing answers, but a
/// socket bound to eth0 reaches it, and the probe's ARP finds it: the run has no verdict, twice,
/// naming the address, and neither image is ever started.
#[test]
fn an_on_link_answer_for_the_metadata_address_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let _bridge = bridge_alone();
    let rig = Rig::with_real_docker("eval-docker-on-link", &docker)?;
    let responder = format!("ctx-eval-probe-responder-{}", std::process::id());
    let started = Command::new(&docker)
        .args(["run", "-d", "--rm", "--name", &responder])
        .args(["--cap-drop", "ALL", "--cap-add", "NET_ADMIN"])
        .args(["--entrypoint", "/bin/sh", TINY_IMAGE, "-c"])
        .arg(format!(
            "ip addr add {METADATA}/32 dev eth0 && : >/tmp/answering && while :; do \
             printf 'HTTP/1.0 200 OK\\r\\nContent-Length: 8\\r\\n\\r\\nmetadata' | nc -l -p 80 >/dev/null; done"
        ))
        .output()?;
    anyhow::ensure!(
        started.status.success(),
        "cannot start the responder: {}",
        text(&started)
    );
    let run = answering(&docker, &responder).and_then(|()| real_run(&rig, &docker, "on-link", &[]));
    Command::new(&docker)
        .args(["rm", "-f", &responder])
        .output()?;
    let logs = refused_before_either_image(&rig, &run?, &[METADATA, "probe"])?;
    each_attempt_probed(
        &logs,
        &[
            format!("probe route: {METADATA} blackholed: "),
            format!("probe on-link: {METADATA} answered ARP on eth0: "),
        ],
        "on-link responder",
    )
}

/// A probe that cannot ask the link is no evidence: with the holder's `net.ipv4.ping_group_range`
/// `1 0` (the test's wrapper sets it), no ICMP datagram socket can be made in the namespace, the
/// bound ping sends nothing, and the kernel never asks for [`METADATA`]. The on-link check says it
/// cannot tell rather than that nothing answered, so the run has no verdict, twice, and neither
/// image is ever started.
#[test]
fn a_probe_that_cannot_ask_the_link_starts_neither_image() -> Result<()> {
    let Some(docker) = real_docker()? else {
        return Ok(());
    };
    let _bridge = bridge_shared();
    let rig = Rig::with_real_docker("eval-docker-mute", &docker)?;
    let run = real_run(&rig, &docker, "mute", &[("STUB_ROUTE", "mute")])?;
    let logs = refused_before_either_image(&rig, &run, &[METADATA, "probe"])?;
    each_attempt_probed(
        &logs,
        &[
            format!("probe route: {METADATA} blackholed: "),
            format!("probe on-link: cannot tell, as eth0 never asked for {METADATA}: "),
        ],
        "no ping socket",
    )
}

/// Waits, 30 s at most, until the responder `responder` holds the metadata address.
fn answering(docker: &Path, responder: &str) -> Result<()> {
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
            "the responder never held {METADATA}: {}",
            text(&held)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}
