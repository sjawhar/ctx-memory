#!/bin/sh
# The eval tests' stand-in for ctx on a run's PATH (tests/eval/rig.rs, CTX): the test replaces each @...@ placeholder before it runs this.
case " $* " in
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
