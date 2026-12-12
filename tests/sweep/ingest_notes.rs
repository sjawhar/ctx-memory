//! The rules page's `ingest_notes` setting.

use anyhow::{Context as _, Result};

use super::{remove_test_root, run_ctx, test_root, write};

#[test]
fn sweep_rejects_unresolvable_ingest_notes_but_accepts_record_path_spellings() -> Result<()> {
    for (configured, valid) in [
        ("../outside.md", false),
        ("./missing.md", false),
        ("./ingest-notes.md", true),
        ("ingest-notes//x.md", true),
    ] {
        let root = test_root("sweep-ingest-notes-setting")?;
        write(&root,"rules.md",&format!("---\ntype: rules\ningest_notes: {configured}\n---\n[[ingest-notes]] [[ingest-notes/x]]\n"))?;
        write(&root, "ingest-notes.md", "---\ntype: index\n---\n# Notes\n")?;
        write(
            &root,
            "ingest-notes/x.md",
            "---\ntype: index\n---\n# Notes\n",
        )?;
        let out = run_ctx(root.to_str().context("UTF-8 root")?, &["sweep"])?;
        assert_eq!(
            out.status.success(),
            valid,
            "{configured}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        if !valid {
            assert!(String::from_utf8_lossy(&out.stdout).contains("ingest_notes"));
        }
        remove_test_root(&root)?;
    }
    Ok(())
}
