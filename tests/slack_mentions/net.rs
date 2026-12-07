//! Stored Slack reads under configured and environment exclusions.

use super::*;

#[test]
fn stored_reads_apply_configured_net_without_opt_in() -> Result<()> {
    assert_stored_read_net(None, &[], None, true)?;
    assert_stored_read_net(Some("exclude_keys = [\"SYNTH\"]"), &[], None, false)
}

#[test]
fn stored_reads_apply_environment_net_without_opt_in() -> Result<()> {
    assert_stored_read_net(None, &[], None, true)?;
    assert_stored_read_net(None, &[("CTX_EXCLUDE_KEYS", "SYNTH")], None, false)
}

#[test]
fn invalid_serving_net_keeps_stored_text_and_warns_without_the_value() -> Result<()> {
    assert_stored_read_net(None, &[], None, true)?;
    for (setting, environment, warning) in [
        (
            Some("exclude_keys = [\"bad-private-key\"]"),
            vec![],
            "exclude_keys",
        ),
        (
            None,
            vec![("CTX_EXCLUDE_KEYS", "bad-private-key")],
            "CTX_EXCLUDE_KEYS",
        ),
        (Some("exclude_terms = [\"XQ\"]"), vec![], "exclude_terms"),
        (Some("exclude_keys = 42"), vec![], "exclude_keys"),
    ] {
        assert_stored_read_net(setting, &environment, Some(warning), false)?;
    }
    Ok(())
}

fn assert_stored_read_net(
    setting: Option<&str>,
    environment: &[(&str, &str)],
    warning: Option<&str>,
    expanded: bool,
) -> Result<()> {
    let root = scratch("stored-read-net")?;
    fixture(&root, Some("SYNTH-12"), &[ASKED_STORED])?;
    if let Some(setting) = setting {
        let path = root.join("tree/ctx.toml");
        write(
            &path,
            &format!("{}\n{setting}\n", fs::read_to_string(&path)?),
        )?;
    }
    let records = root.join(format!("data/windows/{WINDOW}/records.jsonl"));
    let written = fs::read(&records)?;
    let expected = if expanded {
        ASKED_STORED.replace("@U0EXAMPLEA", "@SYNTH-12")
    } else {
        ASKED_STORED.to_owned()
    };
    for arguments in [
        vec!["resolve", ASKED],
        vec!["pending"],
        vec!["delta", "--window", WINDOW],
        vec!["cite", "verify"],
    ] {
        let output = ctx_with_env(&root, &arguments, environment)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{arguments:?}: {stderr}{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let answer = data(&output)?;
        match arguments.first().copied() {
            Some("resolve") => assert!(
                text_at(&answer, "/results/0/text")?.contains(&expected),
                "{answer}"
            ),
            Some("pending" | "delta") => {
                let delta = answer.get("delta").unwrap_or(&answer);
                for path in ["/new_messages/0/excerpt", "/unreviewed/0/replies/0/excerpt"] {
                    assert_eq!(text_at(delta, path)?, expected, "{answer}");
                }
            }
            _ => assert_eq!(answer.get("broken"), Some(&json!([])), "{answer}"),
        }
        let warnings: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("warning: Slack mention filling"))
            .collect();
        if let Some(setting) = warning {
            assert_eq!(warnings.len(), 1, "{stderr}");
            assert!(
                warnings.first().is_some_and(|line| line.contains(setting)),
                "{stderr}"
            );
            for value in ["bad-private-key", "XQ", "42"] {
                assert!(!stderr.contains(value), "{stderr}");
            }
        } else {
            assert!(warnings.is_empty(), "{stderr}");
        }
    }
    assert_eq!(stored(&root, ASKED)?, ASKED_STORED);
    assert_eq!(fs::read(&records)?, written);
    remove_scratch(&root)
}
