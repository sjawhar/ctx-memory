//! Marker coverage and backlog reporting across thread reads.

use anyhow::{ensure, Result};
use serde_json::{json, Value};

use super::harness::{Harness, W1};

fn action(h: &Harness, pending: &Value, done: &[&str]) -> Result<String> {
    std::fs::write(h.root.join("marker-pending.json"), pending.to_string())?;
    std::fs::write(h.root.join("done.json"), json!(done).to_string())?;
    let out = h.run(
        r#"
        pending=$(cat "$TEST_ROOT/marker-pending.json")
        coverage=$(jq -c 'map({key:.,value:"w9"}) | from_entries' "$TEST_ROOT/done.json")
        marker_action "$pending" "$(thread_passable_windows "$coverage")"
    "#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn pending(windows: &[(&str, Option<Value>)], threads: &[(&str, &[&str])]) -> Value {
    json!({"data":{
        "windows":windows.iter().map(|(window,page)| {
            let pointers: Vec<_> = threads.iter().filter(|(_, ws)| ws.contains(window))
                .map(|(key, _)| format!("{key}/0")).collect();
            let mut value = json!({"window":window,"listed_pointers":pointers});
            if let (Some(page), Some(object)) = (page, value.as_object_mut()) {
                object.insert("page".to_owned(), page.clone());
            }
            value
        }).collect::<Vec<_>>(),
        "threads":threads.iter().map(|(key,ws)| json!({"thread_key":key,"new_pointers":[format!("{key}/0")],"windows":ws})).collect::<Vec<_>>()
    }})
}

#[test]
fn marker_action_passes_a_window_only_when_every_thread_in_it_is_done() -> Result<()> {
    let h = Harness::new("thread-marker-all", &[], &json!({}))?;
    let p = pending(
        &[("w1", None), ("w2", None)],
        &[("A", &["w1"]), ("B", &["w1"]), ("C", &["w2"])],
    );
    for (done, want) in [
        (vec!["A", "C"], ""),
        (vec!["A", "B"], "advance w1\n"),
        (vec!["A", "B", "C"], "advance w2\n"),
        (vec!["C"], ""),
    ] {
        assert_eq!(action(&h, &p, &done)?, want);
    }
    Ok(())
}

#[test]
fn an_empty_window_is_passed_with_the_finished_ones() -> Result<()> {
    let h = Harness::new("thread-empty-window", &[], &json!({}))?;
    let p = pending(
        &[("w0", None), ("w1", None), ("w2", None), ("w3", None)],
        &[("A", &["w1"]), ("B", &["w3"])],
    );
    assert_eq!(action(&h, &p, &["A"])?, "advance w2\n");
    Ok(())
}

/// A run of passable windows stops at a page that is not the last: the marker passes the window
/// before it and records the page, and never passes a later window, here `w2`, whose thread is
/// done. Control, in the same test: with the page the last, the run goes on through `w2`.
#[test]
fn marker_action_records_a_page_and_never_passes_a_paged_window() -> Result<()> {
    let h = Harness::new("thread-marker-page", &[], &json!({}))?;
    for (last, want) in [(false, "advance w0\npage w1 A/0\n"), (true, "advance w2\n")] {
        let p = pending(
            &[
                ("w0", None),
                (
                    "w1",
                    Some(json!({"worked":0,"through":1,"last":last,"ends_at":"A/0"})),
                ),
                ("w2", None),
            ],
            &[("A", &["w1"]), ("B", &["w2"])],
        );
        assert_eq!(action(&h, &p, &["A", "B"])?, want, "last: {last}");
    }
    Ok(())
}

/// A marker move that succeeds but leaves `ctx pending` answering the same first window and page
/// stops the run at once with an error that names the window, rather than moving the marker
/// again and again until the job's time runs out.
#[test]
fn a_page_unchanged_after_a_marker_move_stops_the_run() -> Result<()> {
    let h = Harness::new("thread-stuck-page", &["echo:A"], &json!({}))?;
    std::fs::write(h.root.join("marker-stuck"), "")?;
    let out = h.run("run_threads")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(h.lines("moves"), [format!("advance {W1}")], "{stderr}");
    assert!(
        stderr.contains(&format!(
            "run-cycle: ctx pending answered the same page after the marker moved: its first window is still {W1}; the run stops"
        )),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn each_thread_round_writes_the_backlog_line_of_its_own_pending_read() -> Result<()> {
    let h = Harness::new("thread-round-backlog", &[], &json!({}))?;
    let first = json!({"data":{"windows":[{"window":"w1","window_end":"2026-12-12T00:15:00Z","listed_pointers":["echo:A/0"]}],"threads":[{"thread_key":"echo:A","new_pointers":["echo:A/0"],"windows":["w1"]}]}});
    let second = json!({"data":{"windows":[{"window":"w2","window_end":"2026-12-12T00:45:00Z","listed_pointers":["echo:B/0"]}],"threads":[{"thread_key":"echo:B","new_pointers":["echo:B/0"],"windows":["w2"]}]}});
    let empty = json!({"data":{"windows":[],"threads":[]}});
    std::fs::write(h.root.join("pending-1"), first.to_string())?;
    std::fs::write(h.root.join("pending-2"), second.to_string())?;
    std::fs::write(h.root.join("pending-3"), empty.to_string())?;
    // The clock reads 2026-12-12T02:18:00Z, 7,380 s after the first page's window ends.
    let out = h.run(r#"
        date() {
            if [ "$*" = "+%s" ]; then printf '1797041880\n'
            else printf '2026-12-12T02:18:00Z\n'; fi
        }
        job_ctx() {
            case "$*" in
                'pending --threads --json')
                    n=$(cat "$TEST_ROOT/count" 2>/dev/null || echo 0)
                    n=$((n + 1)); printf '%s\n' "$n" > "$TEST_ROOT/count"
                    cat "$TEST_ROOT/pending-$n" ;;
                '--json thread --unit '*) printf '%s\n' '{"data":{"ledger":{"covered_through":"w9","outcome":"written"}}}' ;;
                'extract --session '*) printf '%s\n' '{"type":"message_end"}' ;;
                '--json marker advance '*) printf '%s\n' '{}' ;;
                *) echo "unexpected ctx call: $*" >&2; return 1 ;;
            esac
        }
        read_thread_pending
        run_threads
    "#)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("run-cycle: backlog: "))
        .collect();
    assert_eq!(lines, [
        "run-cycle: backlog: oldest waiting message in window w1; 1 listed message(s) in 1 window(s), 0 later window(s); 7380 s old",
        "run-cycle: backlog: oldest waiting message in window w2; 1 listed message(s) in 1 window(s), 0 later window(s); 5580 s old",
        "run-cycle: backlog: no message waits; 0 s old"
    ]);
    Ok(())
}
