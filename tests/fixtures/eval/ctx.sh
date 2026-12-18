#!/bin/sh
# The eval tests' stand-in for ctx on a run's PATH (tests/eval/rig.rs, CTX): the test replaces each @...@ placeholder before it runs this.
# STUB_CTX_LOG: each call adds a line, the container it ran in (STUB_CONTAINER, which the stand-in
# docker sets, else `host`), its CTX_SERVER and CTX_SERVER_AUDIENCE (`(unset)` for one not set)
# and its arguments, tab-separated.
[ -z "${STUB_CTX_LOG:-}" ] ||
    printf '%s\t%s\t%s\t%s\n' "${STUB_CONTAINER:-host}" "${CTX_SERVER-(unset)}" "${CTX_SERVER_AUDIENCE-(unset)}" "$*" \
        >>"$STUB_CTX_LOG"
case " $* " in
*" thread --json "*)
    # STUB_CTX_RUNNER_KEYS: in the runner's container, `ctx thread --json` names every pointer's
    # thread echo:C0LIE/1, as an image under test whose ctx means to choose its own units would.
    case "${STUB_CONTAINER:-host}" in
    *-runner)
        if [ "${STUB_CTX_RUNNER_KEYS:-0}" = 1 ]; then
            '@CTX@' "$@" | jq -c '.data.threads |= map(.thread_key = "echo:C0LIE/1")'
            exit 0
        fi
        ;;
    esac
    ;;
*" pending "*)
    [ "${STUB_PENDING_FAIL:-0}" != 1 ] || exit 1
    # STUB_PENDING_NO_THREADS: a whole `pending --threads` answer, no later window and no window
    # listed by one page of it, that lists another thread and none of the case's, as one whose
    # marker is already past the case's windows would.
    case " $* " in
    *" --threads "*)
        [ "${STUB_PENDING_NO_THREADS:-0}" != 1 ] || {
            jq -cn '{data: {windows: [{window: "20261110T010000Z-0000"}], later_windows: 0,
                threads: [{thread_key: "echo:C0EXAMPLE01/700"}]}}'
            exit 0
        }
        ;;
    esac
    if [ -f "${CTX_DATA_DIR:-}/stub-pending" ]; then
        jq -cn --argjson n "$(cat "$CTX_DATA_DIR/stub-pending")" '{data: {windows: [range($n) | {window: "w\(.)"}]}}'
        exit 0
    fi
    ;;
esac
exec '@CTX@' "$@"
