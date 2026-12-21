//! The one table of thread-key cases: the keys that `contract.jq`'s `thread_key` and
//! `ctx extract`'s key check (`thread_key_shaped` in `src/extract.rs`) must answer alike. The
//! agent-cycle tests run each case through the jq function, under the jq they are given; the
//! extract tests run each through the jq function and through this build's `ctx extract`.

/// Each key, and whether it is a thread key: a scheme of a lowercase ASCII letter, then
/// lowercase ASCII letters, digits, `+`, `.` or `-`; `:`; then 1 to 2,000 characters, none of
/// them white space (Unicode's `White_Space`) or a control character (Unicode's `Cc`). So a
/// format character (U+200B, U+FEFF), a combining mark and a letter outside ASCII are taken after
/// the `:`, and every white space and control character is refused, the ASCII ones (space, tab,
/// newline, carriage return, the vertical tab, the form feed, escape, DEL) as well as U+0085,
/// the C1 control U+009B and the Unicode spaces and separators. The 2,000 characters are
/// characters, not bytes. No key holds NUL, which no command-line argument can.
pub(super) fn thread_key_cases() -> Vec<(String, bool)> {
    let longest = "a".repeat(2000);
    let widest = "\u{e4}".repeat(2000);
    let mut cases = vec![
        ("echo:A".to_owned(), true),
        (format!("slack:{longest}"), true),
        (format!("echo:{widest}"), true),
        ("git+ssh.v2-x:example.com/widgets#9".to_owned(), true),
        ("slack:C0EXAMPLE01/1793000000.000100".to_owned(), true),
        ("echo:a:b".to_owned(), true),
        ("echo:\u{c4}".to_owned(), true),
        ("echo:a\u{301}".to_owned(), true),
        ("echo:B\u{200b}".to_owned(), true),
        ("echo:B\u{feff}".to_owned(), true),
        (format!("slack:a{longest}"), false),
        (format!("echo:\u{e4}{widest}"), false),
        ("echo:two words".to_owned(), false),
        ("echo:\nB".to_owned(), false),
        ("echo:B\u{1b}[2J".to_owned(), false),
        ("Echo:A".to_owned(), false),
        ("eCho:A".to_owned(), false),
        ("\u{e9}cho:A".to_owned(), false),
        ("e_cho:A".to_owned(), false),
        ("1echo:A".to_owned(), false),
        (":A".to_owned(), false),
        ("echoA".to_owned(), false),
        ("echo:".to_owned(), false),
        (String::new(), false),
    ];
    for refused in [
        '\t', '\n', '\u{b}', '\u{c}', '\r', '\u{1b}', ' ', '\u{7f}', '\u{85}', '\u{9b}', '\u{a0}',
        '\u{1680}', '\u{2000}', '\u{200a}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}',
        '\u{3000}',
    ] {
        cases.push((format!("echo:B{refused}"), false));
    }
    cases
}
