# The eval's summary (evals/README.md, "What scripts/eval prints"): from one line for each run,
# `<case>\t<run>\t<pass|fail|gap>\t<unit>`, it prints the per-run pass rate with its interval,
# the runs the fixture refused, pass^k over units, and last C-eval's summary line:
#   eval: per-run pass rate <r> (95% interval <lo>–<hi>), <passes> of <runs> runs
#   eval: fixture gaps: <g> runs of <c> cases, left out of every rate
#   eval: <units> units, k=<k>: pass^k <p> (95% interval <lo>–<hi>)
#   eval: <cases> cases, k=<k>: pass^k <p> (95% interval <lo>–<hi>), per-run pass rate <r>
# pass^k is the share of cases whose every one of their k runs passed; over units, the share of
# units every run of whose every case passed. A case whose unit is empty is a unit of its own.
# A `gap` run is one whose write the server refused for a record the case holds no file for
# (evals/score.jq): the fixture's limit, no reading of the engine. Such a run counts in no rate,
# and neither does its case, nor a unit whose every case the fixture refused, so every rate is
# over what the fixture could read; the gaps line says how many runs and cases were left out, and
# is printed only where there are any.
# Each interval is the two-sided 95% Clopper–Pearson interval of its share. The per-run interval
# treats the runs as independent, which runs of one case are not, so it is narrower than the
# truth. pass^k's counts cases, which are independent unless cases share a unit (cases cut from
# one thread, say); the units line counts units, which are. Every case must have the same k runs,
# numbered 1 to k, and one unit, or it prints why and exits 1, and so does an input of no run or
# one whose every case the fixture refused.
#
#   awk -F '\t' -f evals/stats.awk runs.tsv
#
# With -v x=<successes> -v n=<trials> it reads nothing and prints that share's interval alone,
# `<lo> <hi>`, as scripts/eval's search summary and judge calibration use it.

BEGIN {
    if (n != "") {
        if (n !~ /^[1-9][0-9]*$/ || x !~ /^[0-9]+$/ || x + 0 > n + 0) bad("cannot read the share " x " of " n)
        printf "%.3f %.3f\n", lower(x + 0, n + 0), upper(x + 0, n + 0)
        done = 1
        exit 0
    }
}

function lnfact(n,    i, s) {
    if (n in lf) return lf[n]
    s = 0
    # Each prefix is kept as the sum passes it: the same additions, in the same order, that a
    # call for that prefix would make, so a later call adds nothing up again.
    for (i = 2; i <= n; i++) {
        s += log(i)
        lf[i] = s
    }
    lf[n] = s
    return s
}
# P(X <= x) for X ~ Binomial(n, p), 0 < p < 1.
function cdf(x, n, p,    i, s, lp, lq, t) {
    lp = log(p); lq = log(1 - p); s = 0
    for (i = 0; i <= x; i++) {
        t = lnfact(n) - lnfact(i) - lnfact(n - i) + i * lp + (n - i) * lq
        # Smaller terms cannot affect this sum's precision; exp may warn on their underflow.
        if (t >= -700) s += exp(t)
    }
    return s
}
# The Clopper–Pearson bounds for x successes of n, at two-sided level 0.05: lower is the p with
# P(X >= x) = 0.025, upper the p with P(X <= x) = 0.025, each found by bisection.
function lower(x, n,    lo, hi, mid, i) {
    if (x == 0) return 0
    lo = 0; hi = 1
    for (i = 0; i < 100; i++) {
        mid = (lo + hi) / 2
        if (1 - cdf(x - 1, n, mid) < 0.025) lo = mid; else hi = mid
    }
    return (lo + hi) / 2
}
function upper(x, n,    lo, hi, mid, i) {
    if (x == n) return 1
    lo = 0; hi = 1
    for (i = 0; i < 100; i++) {
        mid = (lo + hi) / 2
        if (cdf(x, n, mid) > 0.025) lo = mid; else hi = mid
    }
    return (lo + hi) / 2
}
function bad(message) {
    print "eval: " message > "/dev/stderr"
    failed = 1
    exit 1
}
NF != 4 || ($3 != "pass" && $3 != "fail" && $3 != "gap") || $2 !~ /^[1-9][0-9]*$/ {
    bad("cannot read run line " NR ": " $0)
}
{
    if (($1, $2) in seen) bad("case " $1 " has run " $2 " twice")
    seen[$1, $2] = 1
    if (!($1 in runs)) { order[++cases] = $1; all[$1] = 1; unit_of[$1] = $4 }
    if (unit_of[$1] != $4) bad("case " $1 " is in two units: " unit_of[$1] " and " $4)
    # A case with no unit is one of its own, kept apart from any unit's name.
    u = ($4 == "") ? ("case" SUBSEP $1) : ("unit" SUBSEP $4)
    unit_of_case[$1] = u
    if (!(u in unit_all)) { unit_all[u] = 1 }
    runs[$1]++
    if ($2 + 0 > top[$1] + 0) top[$1] = $2 + 0
    # A run the fixture refused is read by nothing: its case, and that case's unit, are left out.
    if ($3 == "gap") { gaps++; gap_case[$1] = 1; next }
    if ($3 == "pass") passes++; else { all[$1] = 0; unit_all[u] = 0 }
    total++
}
END {
    if (done) exit 0
    if (failed) exit 1
    if (cases == 0) bad("no run to summarise")
    k = runs[order[1]]
    for (i = 1; i <= cases; i++) {
        c = order[i]
        if (runs[c] != k || top[c] != k) bad("case " c " has " runs[c] " runs numbered up to " top[c] ", not runs 1 to " k)
        if (c in gap_case) { gap_cases++; continue }
        read_cases++
        unit_read[unit_of_case[c]] = 1
        allpass += all[c]
    }
    if (read_cases == 0) bad("the fixture refused a write of every case, so there is no rate")
    # Each unit's value is 0 or 1, so the order they are summed in does not matter; a unit the
    # fixture refused every case of is left out with them.
    for (u in unit_all) {
        if (!(u in unit_read)) continue
        read_units++
        unitpass += unit_all[u]
    }
    r = passes / total
    p = allpass / read_cases
    printf "eval: per-run pass rate %.3f (95%% interval %.3f\342\200\223%.3f), %d of %d runs\n", r, lower(passes, total), upper(passes, total), passes, total
    if (gaps > 0) printf "eval: fixture gaps: %d runs of %d cases, left out of every rate\n", gaps, gap_cases
    # The judge's lines, when scripts/eval gives them (EVAL_JUDGE_LINES), go before the units line.
    if (ENVIRON["EVAL_JUDGE_LINES"] != "") print ENVIRON["EVAL_JUDGE_LINES"]
    printf "eval: %d units, k=%d: pass^k %.3f (95%% interval %.3f\342\200\223%.3f)\n", read_units, k, unitpass / read_units, lower(unitpass, read_units), upper(unitpass, read_units)
    printf "eval: %d cases, k=%d: pass^k %.3f (95%% interval %.3f\342\200\223%.3f), per-run pass rate %.3f\n", read_cases, k, p, lower(allpass, read_cases), upper(allpass, read_cases), r
}
