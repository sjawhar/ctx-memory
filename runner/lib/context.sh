# shellcheck shell=sh
# The ingest runner's bound on a context file, which run-cycle.sh sources from the directory lib
# beside it after its checks: a cycle's windows (run-cycle.sh), a maintenance pass's chunk
# (passes.sh) and a thread round's worker (threads.sh) each get one file of compact JSON whose
# collection holds an entry for each window, record or thread, `{<identity>, subjects, items,
# unavailable?}`, and all three hold it under its byte bound the same way, here.

# Prints context $1, compact JSON whose entries are the array at key $2, each named by its field
# $3, held under $4 bytes (what its compact JSON takes; the file adds a newline, so it holds at
# most $4). A context within the bound is printed as it is. Past the bound, in four stages, each
# taken only while the context still does not fit:
# 1. the entry whose items take the most bytes loses its items and is marked `unavailable`, then
#    the next, one entry at a time, until the context fits, so the entries that keep their items
#    stay usable;
# 2. every entry loses its subjects too;
# 3. each entry is only its identity and `unavailable`, "its context is larger than the $5
#    allows";
# 4. the whole context is `{"<$2>":[],"unavailable":"the context is larger than the $5 allows"}`,
#    which the ingest skill's context.md reads as no context.
# Each stage it takes is one line on standard error, `run-cycle: $6 context over its bound:
# <stage>`, so the job log says whose context lost what.
bound_context() {
	bound_result="$(printf '%s' "$1" | jq -c --arg collection "$2" --arg identity "$3" \
		--argjson limit "$4" --arg whose "$5" '
		def size: tojson | utf8bytelength;
		def over: .context | size >= $limit;
		{context: ., stages: []}
		| if over then
			([.context[$collection] | to_entries[] | select((.value.items | length) > 0)
				| {index: .key, bytes: (.value.items | tojson | utf8bytelength)}]
				| sort_by(-.bytes) | map(.index)) as $largest_first
			| reduce $largest_first[] as $index (. + {dropped: 0};
				if over then
					.context[$collection][$index] |=
						(.items = [] | .unavailable = "context items exceeded the file limit")
					| .dropped += 1
				else . end)
			| (if .dropped > 0 then
				.stages += ["items left out of \(.dropped) of \(.context[$collection] | length) entries"]
				else . end)
			| del(.dropped)
		else . end
		| if over then
			.context[$collection] |= map(.subjects = [] | .unavailable = "context exceeded the file limit")
			| .stages += ["subjects left out"]
		else . end
		| if over then
			.context[$collection] |= map({($identity): .[$identity],
				unavailable: "its context is larger than the \($whose) allows"})
			| .stages += ["each entry only its \($identity)"]
		else . end
		| if over then
			.context = {($collection): [], unavailable: "the context is larger than the \($whose) allows"}
			| .stages += ["the whole context unavailable"]
		else . end')" || return 1
	printf '%s' "$bound_result" | jq -r --arg label "$6" \
		'.stages[] | "run-cycle: \($label) context over its bound: \(.)"' >&2 || return 1
	printf '%s' "$bound_result" | jq -c '.context'
}
