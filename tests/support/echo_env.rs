use std::process::Command;

pub const ECHO_ENV_NAMES: [&str; 28] = [
    "ECHO_REQUEST_OUT",
    "ECHO_SLEEP",
    "ECHO_PID_OUT",
    "ECHO_WAIT_FOR",
    "ECHO_WAIT_BOUND",
    "ECHO_MEET",
    "ECHO_MEET_COUNT",
    "ECHO_EXIT",
    "ECHO_NO_HELLO",
    "ECHO_RESOLVE",
    "ECHO_THREAD_SIBLING",
    "ECHO_LATE",
    "ECHO_VERSION",
    "ECHO_CONTEXT",
    "ECHO_BAD_SCHEME",
    "ECHO_TWICE",
    "ECHO_THREAD_STATE",
    "ECHO_ERROR_CURSOR",
    "ECHO_FAIL_STREAM",
    "ECHO_NO_END",
    "ECHO_DUPLICATE_END",
    "ECHO_AFTER_END",
    "ECHO_BULK",
    "ECHO_BULK_TEXT",
    "ECHO_HELLO_UNLISTED",
    "ECHO_STOP_STREAM",
    "ECHO_WARNING",
    "ECHO_STDERR",
];

pub fn clear_echo_environment(command: &mut Command) {
    let configured: Vec<_> = command
        .get_envs()
        .filter(|(name, _)| name.to_string_lossy().starts_with("ECHO_"))
        .map(|(name, _)| name.to_os_string())
        .collect();
    for name in configured {
        command.env_remove(name);
    }
    for name in ECHO_ENV_NAMES {
        command.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("ECHO_") {
            command.env_remove(name);
        }
    }
}
