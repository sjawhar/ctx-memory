# shellcheck shell=sh disable=SC2154
# The ingest runner's settle pass, which run-cycle.sh sources from the directory lib beside it
# after its checks: `run-cycle.sh settle` runs `ctx settle` (src/settle.rs), which closes the open
# records whose items are settled once the model reads that they settle them, and marks the meetings
# whose date passed with no notes, by the tree's [settle] table, with no session. It runs alone,
# never inside a cycle, so the minutes it takes come out of no session's. The settings it reads beyond its own (CTX_DATA_DIR, CTX_JOB_TIMEOUT_SECONDS,
# job_started_at, JOB_RESERVE_SECONDS) are the entrypoint's, set before it calls these
# functions, which a check of this file alone cannot see; so it leaves SC2154 out.
#
# It runs the hourly pass in the first run of each UTC hour, and, with CTX_SETTLE_DAILY=1, the daily
# pass over the slice of each UTC hour since the last slice that ran, oldest first, or from the
# current hour's on when none ran yet. A slice more than 23 hours late runs as the one of the same
# hour a day on, and the slices after it follow at their own hours, so a pass that takes longer than
# a day leaves out no slice. A run that crosses into the next hour runs that hour's slice too, so a
# day of runs reads every open record once. An hour that one run spans has no hourly pass of its
# own: the next one reads the same records. A slice that is stopped reads its records from the start
# again, so a run starts a slice after its first only with SETTLE_SLICE_SECONDS left, and leaves it
# to the next run otherwise. The stamps settle/hourly and settle/daily name the UTC hour
# (YYYY-MM-DDTHH) of the last hourly pass and the last daily slice that exited 0, written only then,
# so the next run tries a failed one again; before its first slice, a daily pass with no stamp
# writes the hour before. Each `ctx settle` runs under timeout(1) with what is left of
# SETTLE_SECONDS since the pass started, and of the job's timeout less JOB_RESERVE_SECONDS: a pass
# the budget stops keeps every record it already wrote, since each write lands on its own. A pass
# that fails or runs out of time says why on a `run-cycle: settle failed:` line, and settle_records
# answers 1; after a slice that fails, the run starts no later one.

# The seconds one run of the settle pass takes at most: the hourly pass and the longest slice seen,
# 70 minutes.
SETTLE_SECONDS=5400
# The seconds a slice after a run's first needs left to start.
SETTLE_SLICE_SECONDS=4200

# Sets settle_left to what is left of the settle budget (above), in seconds.
read_settle_left() {
	settle_left=$((settle_started_at + SETTLE_SECONDS - $(date -u +%s)))
	if [ -n "${CTX_JOB_TIMEOUT_SECONDS-}" ]; then
		settle_job_left=$((job_started_at + CTX_JOB_TIMEOUT_SECONDS - JOB_RESERVE_SECONDS - $(date -u +%s)))
		[ "$settle_left" -le "$settle_job_left" ] || settle_left="$settle_job_left"
	fi
}

# Runs `ctx settle` with the arguments given, within what is left of the settle budget (above), and
# prints what it printed. Answers 0 when it passed; otherwise prints that on standard error with a
# `run-cycle: settle failed:` line and answers 1.
run_settle() {
	read_settle_left
	if [ "$settle_left" -le 0 ]; then
		echo "run-cycle: settle failed: no time is left of the settle budget to start ctx settle $*" >&2
		return 1
	fi
	if settled="$(timeout --foreground "$settle_left" ctx settle "$@" 2>&1)"; then
		printf '%s\n' "$settled"
		return 0
	else
		settle_status=$?
	fi
	printf '%s\n' "$settled" >&2
	if [ "$settle_status" -eq 124 ]; then
		echo "run-cycle: settle failed: ctx settle $* ran past the $settle_left s left of the settle budget and was stopped; the records it wrote stay written" >&2
	else
		settle_reason="$(printf '%s\n' "$settled" | sed -n '$p')"
		echo "run-cycle: settle failed: ctx settle $* exited $settle_status${settle_reason:+: $settle_reason}" >&2
	fi
	return 1
}

# The UTC hour, as a stamp names it (YYYY-MM-DDTHH), of the second $1 since the epoch.
settle_hour() {
	date -u -d "@$1" +%Y-%m-%dT%H
}

# The second since the epoch at which the hour the stamp file $1 names starts; nothing when the
# file is missing or names no hour.
settle_stamped() {
	stamped="$(cat "$1" 2>/dev/null)" || return 0
	case "$stamped" in
	[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9])
		date -u -d "${stamped%T*} ${stamped#*T}:00:00" +%s
		;;
	esac
}

# Runs each settle pass that is due (above). Answers 0 when every pass it ran passed, and 1 when one
# failed or ran out of time.
settle_records() {
	settle_started_at=$(date -u +%s)
	settle_dir="$CTX_DATA_DIR/settle"
	if [ ! -d "$settle_dir" ] && ! mkdir -m 0700 "$settle_dir"; then
		echo "run-cycle: settle failed: could not make $settle_dir" >&2
		return 1
	fi
	settle_failed=false
	settle_now=$(($(date -u +%s) / 3600 * 3600))
	if [ "$(settle_stamped "$settle_dir/hourly")" != "$settle_now" ]; then
		if ! run_settle --hourly; then
			settle_failed=true
		elif ! settle_hour "$settle_now" >"$settle_dir/hourly"; then
			echo "run-cycle: settle failed: could not write $settle_dir/hourly" >&2
			settle_failed=true
		fi
	fi
	if [ "${CTX_SETTLE_DAILY-}" = 1 ]; then
		settle_first_slice=true
		settle_last="$(settle_stamped "$settle_dir/daily")"
		while :; do
			settle_now=$(($(date -u +%s) / 3600 * 3600))
			if [ -z "$settle_last" ]; then
				settle_last=$((settle_now - 3600))
				if ! settle_hour "$settle_last" >"$settle_dir/daily"; then
					echo "run-cycle: settle failed: could not write $settle_dir/daily" >&2
					settle_failed=true
					break
				fi
			fi
			settle_next=$((settle_last + 3600))
			while [ "$settle_next" -lt $((settle_now - 82800)) ]; do
				settle_next=$((settle_next + 86400))
			done
			[ "$settle_next" -le "$settle_now" ] || break
			settle_slice="$(settle_hour "$settle_next")"
			read_settle_left
			if [ "$settle_first_slice" = false ] && [ "$settle_left" -lt "$SETTLE_SLICE_SECONDS" ]; then
				echo "run-cycle: settle: the daily slice of $settle_slice waits for the next run: $settle_left s are left of the settle budget, and a slice needs $SETTLE_SLICE_SECONDS"
				break
			fi
			settle_first_slice=false
			if ! run_settle --daily --slice "${settle_slice##*T}"; then
				settle_failed=true
				break
			fi
			if ! printf '%s\n' "$settle_slice" >"$settle_dir/daily"; then
				echo "run-cycle: settle failed: could not write $settle_dir/daily" >&2
				settle_failed=true
				break
			fi
			settle_last="$settle_next"
		done
	fi
	[ "$settle_failed" = false ]
}
