#!/bin/sh
# The eval tests' stand-in for ctx on a run's PATH (tests/eval/rig.rs, CTX): the test replaces each @...@ placeholder before it runs this.
case " $* " in
*" pending "*)
    [ "${STUB_PENDING_FAIL:-0}" != 1 ] || exit 1
    # STUB_PENDING_NO_THREADS: a `pending --threads` answer that lists none of the case's threads,
    # as one whose marker is already past them would.
    case " $* " in
    *" --threads "*)
        [ "${STUB_PENDING_NO_THREADS:-0}" != 1 ] || {
            jq -cn '{data: {windows: [], threads: []}}'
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
