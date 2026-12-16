/**
 * The ingest cycle's only way to read the graph and to write it: seven omp tools that run one
 * read subcommand of `ctx --json` each, and two that hand records to `ctx record put` on standard
 * input and remove one with `ctx record rm`, with the puts that unlink it, so the session needs no
 * tool that writes a file.
 * run-cycle.sh loads this module with --trusted-extension from /opt/ctx-memory, which is root's.
 * That flag makes omp load this module and discover no other extension; it does not stop omp
 * discovering custom tools or MCP servers, which the image closes by keeping every place they are
 * read from root's (docs/deployment.md, checked by run-cycle.sh). No shell runs: the arguments are
 * a fixed argv with `--` before each free word (a path, a pointer, a query, an entity), so nothing
 * in one is read as an option or as shell.
 *
 * A read returns ctx's JSON answer whole, or refuses one longer than READ_LIMIT_BYTES and returns
 * none of it: a guarded write built on a cut read would drop what the read lost. A refused answer
 * is never paged: a page of one JSON envelope is not JSON, and two pages can come from two
 * versions of a record that another session wrote between them.
 *
 * Several records go together as one JSON list to `ctx record put --batch -`, which the server
 * checks against the tree with all of them in it and commits in one commit, so new records that
 * link each other can be written at all. Every write names the hash of the text it read, so a
 * record another session changed meanwhile is refused as stale and read again, and no session's
 * update is lost to another's. A record a page links is removed in one change with that page's
 * put that takes the link out: removed alone it would leave a link with no record, which the
 * server refuses.
 */
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import type { ExtensionAPI } from "@oh-my-pi/pi-coding-agent";

/**
 * The most a read tool returns, in bytes: 1.19 times the largest thread and 1.63 times the largest
 * record measured, and about 65,000 tokens.
 */
const READ_LIMIT_BYTES = 262144;

/** The seven read tools; each runs one read subcommand of `ctx --json`. */
type ReadTool =
	| "ctx_rules"
	| "ctx_record_show"
	| "ctx_resolve"
	| "ctx_open"
	| "ctx_pending"
	| "ctx_search"
	| "ctx_dossier";

/** What a read tool's refusal of a too-long answer tells the session to ask instead. */
function askInstead(tool: ReadTool, argv: string[]): string {
	switch (tool) {
		case "ctx_resolve":
			return argv.includes("--thread")
				? "Ask again with fewer pointers, or a smaller newest, and count the messages left out as unread."
				: "Resolve fewer pointers in one call.";
		case "ctx_record_show":
			return "This record cannot be read whole here: write nothing to it, and name it in your report as too long to read.";
		case "ctx_search":
			return "Ask again with limit 100, or with a more distinctive word, and say in your report that the search was cut.";
		case "ctx_open":
			return "Ask again with an owner or waiting_on filter, or with overdue: true, and say in your report that the list was cut.";
		case "ctx_pending":
			return "Ask again with limit 1. If that is refused too, the window's next message is too long to list even alone: write nothing, name this in your report, and end without the result line.";
		case "ctx_dossier":
			return "Name the entity more narrowly.";
		case "ctx_rules":
			return "The rules page and schemas are too long to read: write nothing, name this in your report, and end without the result or completion line.";
	}
}

/**
 * Runs `ctx --json <argv>` for read tool `tool`. A missing record (exit 2) or a pointer that names
 * no message (exit 1) fails with ctx's own JSON answer, which the job log reads as exit-<n>.
 */
async function readCtx(tool: ReadTool, argv: string[], signal: AbortSignal | undefined) {
	const child = Bun.spawn(["ctx", "--json", ...argv], {
		stdin: "ignore",
		stdout: "pipe",
		stderr: "pipe",
		signal,
	});
	const [stdout, stderr, exitCode] = await Promise.all([
		new Response(child.stdout).arrayBuffer(),
		new Response(child.stderr).text(),
		child.exited,
	]);
	const bytes = stdout.byteLength;
	const reply = (text: string, isError: boolean, tooLong = false) => ({
		content: [{ type: "text" as const, text }],
		details: tooLong ? { exitCode, bytes, tooLong } : { exitCode, bytes },
		isError,
	});
	if (bytes > READ_LIMIT_BYTES) {
		return reply(
			`answer too long: ${bytes} bytes, over the ${READ_LIMIT_BYTES}-byte limit of ${tool}; nothing of it was returned. ${askInstead(tool, argv)}`,
			true,
			true,
		);
	}
	if (bytes === 0) {
		const subcommand = argv[0] === "record" ? "record show" : argv[0];
		return reply(stderr.trim() || `ctx ${subcommand} exited ${exitCode}`, true);
	}
	const text = new TextDecoder().decode(stdout);
	return reply(text.endsWith("\n") ? text.slice(0, -1) : text, exitCode !== 0);
}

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
		throw new Error(`ctx ${args.slice(0, 2).join(" ")} returned no per-record change evidence`);
	}
	return {
		content: [{ type: "text" as const, text: text || "ok" }],
		details: readChanges ? { exitCode: code, changes } : { exitCode: code },
	};
}

/** A record a write puts, whole, with the hash of the text it starts from. */
type RecordFile = { path: string; content: string; expect_sha256: string };
type RecordDelete = { path: string; expect_sha256: string };

/**
 * Runs `ctx record rm <path>`, or, with `expect_sha256`, one change that also removes `deletes`
 * with `--rm <path> <hash>` and puts `records` with `--put <path> <file> <hash>`. Each record's text
 * goes in a file of a directory only this process can read, removed once ctx has answered.
 */
async function removeRecord(
	path: string,
	expect: string | undefined,
	deletes: RecordDelete[],
	records: RecordFile[],
	signal: AbortSignal | undefined,
) {
	if (expect === undefined) {
		if (deletes.length > 0 || records.length > 0) {
			throw new Error("ctx_record_rm needs expect_sha256 with deletes or records");
		}
		// With --json, as every other write: a failure comes back as ctx's envelope, whose
		// error.message the job log reads (a timeout among them), and a success with its changes.
		return ctx(["record", "rm", "--", path], undefined, signal, true);
	}
	const directory = await mkdtemp(join(tmpdir(), "ctx-record-rm-"));
	try {
		const removes: string[] = [];
		for (const record of deletes) {
			removes.push("--rm", record.path, record.expect_sha256);
		}
		const puts: string[] = [];
		for (const [index, record] of records.entries()) {
			const file = join(directory, `${index}.md`);
			await writeFile(file, record.content, { mode: 0o600 });
			puts.push("--put", record.path, file, record.expect_sha256);
		}
		return await ctx(
			["record", "rm", "--expect-sha256", expect, ...removes, ...puts, "--", path],
			undefined,
			signal,
			true,
		);
	} finally {
		await rm(directory, { recursive: true, force: true });
	}
}

export default function (pi: ExtensionAPI) {
	const z = pi.zod;
	const digest = z.string().regex(/^[0-9a-f]{64}$/);
	const sha256 = z.string().regex(/^([0-9a-f]{64}|absent)$/);
	const recordFile = z.object({
		path: z.string().describe("Tree-relative path of the record, such as decisions/renewal.md"),
		content: z.string().describe("The whole record: frontmatter and body"),
		expect_sha256: sha256.describe(
			"data.sha256 that ctx_record_show returned for the text this write starts from, " +
				"or absent for a path that holds no record",
		),
	});
	pi.registerTool({
		name: "ctx_record_put",
		label: "Record put",
		description:
			"Write records to the graph through the ctx server, each whole: one record, or several records " +
			"the server checks together and commits in one commit or not at all. A new record goes in the " +
			"same call as the parent or index page that links it, and new records that link each other go " +
			"in one call. " +
			"Each names the data.sha256 that ctx_record_show returned for the text it read, or `absent` " +
			"for a new path. A refused write fails with its findings and changes nothing, for every record " +
			"it holds; one that fails with stale_record changed since it was read: read it again and write " +
			"it again. A put the server does not answer in time is sent again by ctx itself, and a put whose " +
			"records already hold its text is answered as written. The JSON answer reports whether each " +
			"record's content changed.",
		parameters: z.object({
			records: z
				.array(recordFile)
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
		description:
			"Remove one record from the graph through the ctx server: `ctx record rm <path>`. A record a " +
			"page links goes in one change with that page's put that takes the link out: give the record's " +
			"expect_sha256 and, in records, the page's whole text without the link and its data.sha256. " +
			"Removed alone, it would leave a link with no record, which the server refuses. The change " +
			"commits all of it or none. To remove records that link only each other, give the extra " +
			"records in deletes, each with its path and data.sha256, and give expect_sha256 for the " +
			"primary record too.",
		parameters: z.object({
			path: z.string().describe("Tree-relative path of the record"),
			expect_sha256: digest
				.optional()
				.describe("data.sha256 that ctx_record_show returned; needed with deletes or records"),
			deletes: z
				.array(
					z.object({
						path: z.string().describe("Tree-relative path of another record to remove"),
						expect_sha256: digest.describe("data.sha256 that ctx_record_show returned for this record"),
					}),
				)
				.max(50)
				.optional()
				.describe("Other records to remove in the same change"),
			records: z
				.array(recordFile)
				.max(50)
				.optional()
				.describe("The pages to write in the same change, each without its link to the record"),
		}),
		approval: "write",
		loadMode: "essential",
		execute: (_id, params, signal) =>
			removeRecord(params.path, params.expect_sha256, params.deletes ?? [], params.records ?? [], signal),
	});
	const whole =
		` It returns ctx's JSON answer whole. An answer over ${READ_LIMIT_BYTES} bytes is refused: the tool returns ` +
		"none of it and says what to ask instead.";
	pi.registerTool({
		name: "ctx_rules",
		label: "Rules",
		description:
			"Read the tree's rules page and schemas: `ctx --json rules`. data.text is the page, data.schemas " +
			"the schemas, and data.ingest_notes the path of the ingest notes, when the tree has them." +
			whole,
		parameters: z.object({}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, _params, signal) => readCtx("ctx_rules", ["rules"], signal),
	});
	pi.registerTool({
		name: "ctx_record_show",
		label: "Record show",
		description:
			"Read one record: `ctx --json record show -- <path>`. data.text is the record and data.sha256 " +
			"its hash, which a write of it names as expect_sha256." +
			whole,
		parameters: z.object({
			path: z.string().describe("Tree-relative path of the record, such as decisions/renewal.md"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) =>
			readCtx("ctx_record_show", ["record", "show", "--", params.path], signal),
	});
	pi.registerTool({
		name: "ctx_resolve",
		label: "Resolve",
		description:
			"Read the messages that pointers name: `ctx --json resolve [--thread] [--newest <n>] -- " +
			"<pointer>…`. With thread, each pointer's whole thread; with newest too, only its newest " +
			"messages, and omitted_messages counts the rest." +
			whole,
		parameters: z.object({
			pointers: z.array(z.string()).min(1).max(50).describe("The pointers to read, such as echo:C0EXAMPLE01/1"),
			thread: z.boolean().optional().describe("Read each pointer's whole thread"),
			newest: z
				.number()
				.int()
				.min(1)
				.max(1000)
				.optional()
				.describe("With thread: read only this many of the newest messages of each thread"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) => {
			if (params.newest !== undefined && params.thread !== true) throw new Error("newest needs thread");
			const argv = [
				"resolve",
				...(params.thread ? ["--thread"] : []),
				...(params.newest !== undefined ? ["--newest", String(params.newest)] : []),
				"--",
				...params.pointers,
			];
			return readCtx("ctx_resolve", argv, signal);
		},
	});
	pi.registerTool({
		name: "ctx_open",
		label: "Open",
		description:
			"List the open decisions, commitments and questions: `ctx --json open [--owner=<name>]… " +
			"[--waiting-on=<name>]… [--overdue]`." +
			whole,
		parameters: z.object({
			owner: z.array(z.string()).optional().describe("Keep the items one of these people owns"),
			waiting_on: z.array(z.string()).optional().describe("Keep the items that wait on one of these people"),
			overdue: z.boolean().optional().describe("Keep the items whose revisit_by or due date has passed"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) => {
			const owners = params.owner ?? [];
			const waiting = params.waiting_on ?? [];
			// ctx splits each name at commas, so a name that holds one would become two filters.
			if ([...owners, ...waiting].some((name) => name.includes(","))) {
				throw new Error("a name with a comma cannot be passed");
			}
			const argv = [
				"open",
				...owners.map((name) => `--owner=${name}`),
				...waiting.map((name) => `--waiting-on=${name}`),
				...(params.overdue ? ["--overdue"] : []),
			];
			return readCtx("ctx_open", argv, signal);
		},
	});
	pi.registerTool({
		name: "ctx_pending",
		label: "Pending",
		description: "List the windows that wait for ingest, oldest first: `ctx --json pending [--limit <n>]`." + whole,
		parameters: z.object({
			limit: z.number().int().min(1).optional().describe("List at most this many windows"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) =>
			readCtx("ctx_pending", ["pending", ...(params.limit !== undefined ? ["--limit", String(params.limit)] : [])], signal),
	});
	pi.registerTool({
		name: "ctx_search",
		label: "Search",
		description:
			"Search the tree: `ctx --json search [--limit <n>] [--verbatim] -- <query>`. limit 0 lists every hit." +
			whole,
		parameters: z.object({
			query: z.string().describe("The words to search for, as one string"),
			limit: z.number().int().min(0).optional().describe("List at most this many hits; 0 lists every hit"),
			verbatim: z.boolean().optional().describe("Keep only direct-source records"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) => {
			const argv = [
				"search",
				...(params.limit !== undefined ? ["--limit", String(params.limit)] : []),
				...(params.verbatim ? ["--verbatim"] : []),
				"--",
				params.query,
			];
			return readCtx("ctx_search", argv, signal);
		},
	});
	pi.registerTool({
		name: "ctx_dossier",
		label: "Dossier",
		description: "Find the records that mention an entity: `ctx --json dossier -- <entity>`." + whole,
		parameters: z.object({
			entity: z.string().describe("The person, project or other entity to look for"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) => readCtx("ctx_dossier", ["dossier", "--", params.entity], signal),
	});
}
