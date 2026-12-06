//! Thread keys for stored source messages.

/// The source's explicit thread, a GitHub item, or the message itself.
#[must_use]
pub fn key(pointer: &str, thread: Option<&str>) -> String {
    if let Some(thread) = thread {
        return thread.to_owned();
    }
    if let Some((_, suffix)) = pointer
        .strip_prefix("github:")
        .and_then(|item| item.split_once('#'))
    {
        let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            return pointer[..pointer.len() - suffix.len() + digits].to_owned();
        }
    }
    pointer.to_owned()
}

#[cfg(test)]
mod tests {
    use super::key;

    #[test]
    fn a_slack_parent_and_its_reply_share_the_parents_pointer() {
        let parent = "slack:C0EXAMPLE01/1700000000.000100";
        assert_eq!(key(parent, None), parent);
        assert_eq!(
            key("slack:C0EXAMPLE01/1700000000.000200", Some(parent)),
            parent
        );
    }

    #[test]
    fn a_lone_slack_message_is_its_own_thread() {
        assert_eq!(
            key("slack:C0EXAMPLE01/1700000000.000300", None),
            "slack:C0EXAMPLE01/1700000000.000300"
        );
    }

    #[test]
    fn a_slack_reply_under_a_renamed_scheme_keys_by_its_parent() {
        assert_eq!(
            key("work:C0EXAMPLE01/2.000", Some("work:C0EXAMPLE01/1.000")),
            "work:C0EXAMPLE01/1.000"
        );
    }

    #[test]
    fn a_gmail_message_keys_by_its_thread() {
        assert_eq!(
            key(
                "gmail:18c0ffee00000001",
                Some("gmail:thread/18c0ffee00000000")
            ),
            "gmail:thread/18c0ffee00000000"
        );
    }

    #[test]
    fn every_github_form_keys_by_its_item() {
        for suffix in [
            "",
            "/comment/11",
            "/review/12",
            "/review-comment/13",
            "/review-request/14",
            "/assigned/15",
        ] {
            assert_eq!(
                key(&format!("github:example-org/widgets#42{suffix}"), None),
                "github:example-org/widgets#42"
            );
        }
        assert_eq!(
            key("github:example-org/widgets@0123abcd", None),
            "github:example-org/widgets@0123abcd"
        );
        assert_eq!(
            key("github:example-org/widgets.js#7/comment/1", None),
            "github:example-org/widgets.js#7"
        );
        assert_eq!(
            key("github:example-org/widgets#x/comment/1", None),
            "github:example-org/widgets#x/comment/1"
        );
        assert_eq!(
            key(
                "github:example-org/widgets#42/comment/1",
                Some("custom:root")
            ),
            "custom:root"
        );
    }

    #[test]
    fn a_drive_file_and_a_calendar_event_are_their_own_threads() {
        assert_eq!(key("drive:1AbCdEf", None), "drive:1AbCdEf");
        assert_eq!(
            key("gcal:team@example.org/E1", None),
            "gcal:team@example.org/E1"
        );
    }

    #[test]
    fn a_matrix_reply_keys_by_its_root() {
        assert_eq!(
            key("matrix:!r:example.org/$b", Some("matrix:!r:example.org/$a")),
            "matrix:!r:example.org/$a"
        );
    }
}
