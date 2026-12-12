/**
 * The ingest cycle's only way to write: two omp tools that hand records to `ctx record put` on
 * standard input and remove one with `ctx record rm`, so the session needs no tool that writes a
 * file. run-cycle.sh loads this module with --trusted-extension from /opt/ctx-memory, which is
 * root's. That flag makes omp load this module and discover no other extension; it does not stop
 * omp discovering custom tools or MCP servers, which the image closes by keeping every place they
 * are read from root's (docs/deployment.md, checked by run-cycle.sh). No shell runs: the
 * arguments are a fixed argv with the record's path after `--`, so nothing in a path or a record
 * is read as an option or as shell. Several records go together as one JSON list to
 * `ctx record put --batch -`, which the server checks against the tree with all of them in it
 * and commits in one commit, so new records that link each other can be written at all. Every
 * write names the hash of the text it read, so a record another session changed meanwhile is
 * refused as stale and read again, and no session's update is lost to another's.
 */
import type { ExtensionAPI } from "@oh-my-pi/pi-coding-agent";

async function ctx(
	args: string[],
	input: string | undefined,
	signal: AbortSignal | undefined,
	readChanges = false,
) {
	const child = Bun.spawn(["ctx", ...(readChanges ? ["--json"] : []), ...args], {
		stdin: input === undefined ? "ignore" : new TextEncoder().encode(input),
		stdout: "pipe",
		stderr: "pipe",
		signal,
	});
	const [stdout, stderr, code] = await Promise.all([
		new Response(child.stdout).text(),
		new Response(child.stderr).text(),
		child.exited,
	]);
	const text = [stdout.trim(), stderr.trim()].filter(Boolean).join("\n");
	// A refused write exits non-zero and prints its findings; the call fails with them.
	if (code !== 0) throw new Error(text || `ctx ${args.slice(0, 2).join(" ")} exited ${code}`);
	const changes: unknown = readChanges ? JSON.parse(stdout)?.data?.changes : undefined;
	if (readChanges && !Array.isArray(changes)) {
		throw new Error("ctx record put returned no per-record change evidence");
	}
	return {
		content: [{ type: "text" as const, text: text || "ok" }],
		details: readChanges ? { exitCode: code, changes } : { exitCode: code },
	};
}

export default function (pi: ExtensionAPI) {
	const z = pi.zod;
	pi.registerTool({
		name: "ctx_record_put",
		label: "Record put",
		description:
			"Write records to the graph through the ctx server, each whole: one record, or several records " +
			"the server checks together and commits in one commit or not at all. A new record goes in the " +
			"same call as the parent or index page that links it, and new records that link each other go " +
			"in one call. " +
			"Each names the sha256 `ctx record show <path> --json` gave for the text it read, or `absent` " +
			"for a new path. A refused write fails with its findings and changes nothing, for every record " +
			"it holds; one that fails with stale_record changed since it was read: read it again and write " +
			"it again. The JSON answer reports whether each record's content changed.",
		parameters: z.object({
			records: z
				.array(
					z.object({
						path: z.string().describe("Tree-relative path of the record, such as decisions/renewal.md"),
						content: z.string().describe("The whole record: frontmatter and body"),
						expect_sha256: z
							.string()
							.regex(/^([0-9a-f]{64}|absent)$/)
							.describe(
								"data.sha256 of `ctx record show <path> --json` for the text this write starts from, " +
									"or absent for a path that holds no record",
							),
					}),
				)
				.min(1)
				.describe(
					"The records to write in one commit: one, or each new record with the parent or index page that links it",
				),
		}),
		approval: "write",
		loadMode: "essential",
		execute: (_id, params, signal) => {
			const [only, ...rest] = params.records;
			if (only === undefined) throw new Error("ctx_record_put needs at least one record");
			if (rest.length === 0)
				return ctx(
					["record", "put", "--expect-sha256", only.expect_sha256, "--", only.path, "-"],
					only.content,
					signal,
					true,
				);
			return ctx(["record", "put", "--batch", "-"], JSON.stringify(params.records), signal, true);
		},
	});
	pi.registerTool({
		name: "ctx_record_rm",
		label: "Record rm",
		description: "Remove one record from the graph through the ctx server: `ctx record rm <path>`.",
		parameters: z.object({
			path: z.string().describe("Tree-relative path of the record"),
		}),
		approval: "write",
		loadMode: "essential",
		execute: (_id, params, signal) => ctx(["record", "rm", "--", params.path], undefined, signal),
	});
}
