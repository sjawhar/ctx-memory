#!/bin/sh
# The eval tests' stand-in for ctx on a run's PATH (tests/eval/rig.rs, CTX): the test replaces each @...@ placeholder before it runs this.
case " $* " in
*" pending "*)
    [ "${STUB_PENDING_FAIL:-0}" != 1 ] || exit 1
    if [ -f "${CTX_DATA_DIR:-}/stub-pending" ]; then
        jq -cn --argjson n "$(cat "$CTX_DATA_DIR/stub-pending")" '{data: {windows: [range($n) | {window: "w\(.)"}]}}'
        exit 0
    fi
    ;;
esac
exec '@CTX@' "$@"
