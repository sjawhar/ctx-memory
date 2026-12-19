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
 * none of it: a guarded write built on a cut read would drop what the read lost. The one answer it
 * returns in parts is ctx_resolve's of one pointer without thread, one message that no smaller ask
 * can return whole. Paging an answer had two faults: a page of one JSON envelope is not JSON, and
 * two pages can come from two versions of a message that changed between them. A part has
 * neither: it is JSON of its own, `{pointer, sha256, part, parts, text}`, whose texts join into
 * ctx's answer byte for byte, and every part comes from the one copy of that answer the tool keeps
 * for the session, named by its sha256, so the parts never mix two versions. Several pointers and
 * a thread are still refused, though parts would fix those faults for them too: a smaller ask
 * (fewer pointers, a smaller newest) returns each message whole, with nothing to join, and a
 * thread's refusal keeps its count of the messages left out as unread. A record over the limit is
 * refused too.
 *
 * Several records go together as one JSON list to `ctx record put --batch -`, which the server
 * checks against the tree with all of them in it and commits in one commit, so new records that
 * link each other can be written at all. Every write names the hash of the text it read, so a
 * record another session changed meanwhile is refused as stale and read again, and no session's
 * update is lost to another's. A record a page links is removed in one change with that page's
 * put that takes the link out: removed alone it would leave a link with no record, which the
 * server refuses.
 */
import { Buffer } from "node:buffer";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { env } from "node:process";

import type { ExtensionAPI } from "@oh-my-pi/pi-coding-agent";

/**
 * The most a read tool returns, in bytes: 1.19 times the largest thread and 1.63 times the largest
 * record measured, and about 65,000 tokens of plain text. A part of an answer returned in parts
 * holds ctx's JSON escaped again, so text full of quotes and backslashes takes more: one such part
 * measured about 118,000 tokens.
 */
const READ_LIMIT_BYTES = 262144;

/**
 * The longest pointer ctx_resolve takes, in characters: ctx's own limit, MAX_POINTER_BYTES in
 * src/source/mod.rs, 2,048 bytes, which no source may exceed. A character takes at least one byte,
 * so every pointer ctx stores passes.
 */
const POINTER_CHARACTERS = 2048;

/**
 * The least room, in bytes, a part must leave for its text: a part's other fields, the pointer
 * escaped among them, may take the rest. A pointer within POINTER_CHARACTERS takes at most 12,288
 * bytes, so this refuses nothing the schema lets through; it keeps a change to that cap from
 * cutting an answer into one part per character.
 */
const PART_TEXT_ROOM_BYTES = READ_LIMIT_BYTES / 2;

/** How many answers read in parts the tool keeps for a session, the newest first. */
const KEPT_ANSWERS = 4;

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
				? "Ask again with fewer pointers, or a smaller newest, and count the messages left out as unread. If newest 1 is refused too, read the messages you need each by its own pointer, without thread: an answer to one pointer comes back in parts."
				: "Resolve fewer pointers in one call: an answer to one pointer comes back in parts.";
		case "ctx_record_show":
			return "This record cannot be read whole here: write nothing to it, and name it in your report as too long to read.";
		case "ctx_search":
			return "Ask again with limit 100, or with a more distinctive word, and say in your report that the search was cut.";
		case "ctx_open":
			return "Ask again with an owner or waiting_on filter, or with overdue: true, and say in your report that the list was cut.";
		case "ctx_pending":
			return "Ask again with limit 1. If that is refused too, the window's next message is too long to list even alone: write nothing, name this in your report, and end without the result line.";
		case "ctx_dossier":
			return "Name the entity more narrowly, or ask with named: true for only the records with that name.";
		case "ctx_rules":
			return "The rules page and schemas are too long to read: write nothing, name this in your report, and end without the result or completion line.";
	}
}

/** What `ctx --json <argv>` printed and how it exited. */
type CtxRun = { stdout: ArrayBuffer; stderr: string; exitCode: number };

/**
 * What a read tool's details say of ctx's answer: how ctx exited and the answer's bytes, its final
 * newline among them; with `tooLong` when the tool refused the answer as over READ_LIMIT_BYTES, or,
 * for a part of an answer ctx_resolve returns in parts, which part it is, how many parts the answer
 * has and the answer's sha256. runner/lib/sessions.sh reads these fields for the job log.
 */
type ReadDetails =
	| { exitCode: number; bytes: number }
	| { exitCode: number; bytes: number; tooLong: true }
	| { exitCode: number; bytes: number; part: number; parts: number; sha256: string };

/** What a read tool returns: ctx's answer, a part of it, or why none of it came back. */
type ReadResult = { content: { type: "text"; text: string }[]; details: ReadDetails; isError: boolean };

/** Runs `ctx --json <argv>`. */
async function runCtx(argv: string[], signal: AbortSignal | undefined): Promise<CtxRun> {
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
	return { stdout, stderr, exitCode };
}

/** ctx's answer, `stdout` less its final newline: what a read tool returns of it. */
function answerText(stdout: ArrayBuffer): string {
	const text = new TextDecoder().decode(stdout);
	return text.endsWith("\n") ? text.slice(0, -1) : text;
}

/**
 * Read tool `tool`'s refusal of `run`, ctx's answer over READ_LIMIT_BYTES: none of it, and
 * `advice` on what to ask instead.
 */
function tooLongReply(tool: ReadTool, run: CtxRun, advice: string): ReadResult {
	const bytes = run.stdout.byteLength;
	return {
		content: [
			{
				type: "text",
				text: `answer too long: ${bytes} bytes, over the ${READ_LIMIT_BYTES}-byte limit of ${tool}; nothing of it was returned. ${advice}`,
			},
		],
		details: { exitCode: run.exitCode, bytes, tooLong: true },
		isError: true,
	};
}

/**
 * What read tool `tool` returns of `run`, ctx's answer to `argv`. A missing record (exit 2) or a
 * pointer that names no message (exit 1) fails with ctx's own JSON answer, which the job log reads
 * as exit-<n>.
 */
function readReply(tool: ReadTool, argv: string[], run: CtxRun): ReadResult {
	const { stdout, stderr, exitCode } = run;
	const bytes = stdout.byteLength;
	if (bytes > READ_LIMIT_BYTES) return tooLongReply(tool, run, askInstead(tool, argv));
	const reply = (text: string, isError: boolean): ReadResult => ({
		content: [{ type: "text", text }],
		details: { exitCode, bytes },
		isError,
	});
	if (bytes === 0) {
		const subcommand = argv[0] === "record" ? "record show" : argv[0];
		return reply(stderr.trim() || `ctx ${subcommand} exited ${exitCode}`, true);
	}
	return reply(answerText(stdout), exitCode !== 0);
}

/** Runs `ctx --json <argv>` for read tool `tool`, and returns what readReply makes of it. */
async function readCtx(tool: ReadTool, argv: string[], signal: AbortSignal | undefined) {
	return readReply(tool, argv, await runCtx(argv, signal));
}

/**
 * The bytes JSON.stringify writes for each ASCII character inside a string: 2 for `"`, `\` and
 * the control characters with a short escape, 6 for the other control characters, 1 for the rest.
 */
const ASCII_JSON_BYTES = Array.from(
	{ length: 128 },
	(_, code) => JSON.stringify(String.fromCharCode(code)).length - 2,
);

/**
 * The bytes `character`, one code point, takes inside a JSON string as JSON.stringify writes it:
 * ASCII_JSON_BYTES for an ASCII character, 6 for a lone surrogate, which it escapes as `\uXXXX`,
 * and the UTF-8 bytes of any other character, which it writes as it is.
 */
function jsonBytes(character: string): number {
	const code = character.codePointAt(0) ?? 0;
	const ascii = ASCII_JSON_BYTES[code];
	if (ascii !== undefined) return ascii;
	return code >= 0xd800 && code <= 0xdfff ? 6 : Buffer.byteLength(character);
}

/**
 * The most minutes a part says, of time left or of the stop threshold, so the room a part keeps for
 * them is bounded.
 */
const MAX_MINUTES = 99999.9;

/**
 * What the runner tells this session of its time (start_session in runner/lib/sessions.sh):
 * `endsAt`, the second (since the epoch) at which its time limit stops it, from
 * CTX_SESSION_ENDS_AT, and `stopAt`, the minutes a session of its kind needs after its last read to
 * write and finish, from CTX_SESSION_STOP_AT_MINUTES; each undefined or null when it gives none.
 */
type SessionTime = { readonly endsAt: number | undefined; readonly stopAt: number | null };

/** This session's time, as the runner gives it in the environment. */
function sessionTime(): SessionTime {
	const endsAt = Number(env.CTX_SESSION_ENDS_AT);
	const stop = env.CTX_SESSION_STOP_AT_MINUTES?.trim() ?? "";
	const stopAt = Number(stop);
	return {
		endsAt: Number.isFinite(endsAt) && endsAt > 0 ? endsAt : undefined,
		stopAt: stop !== "" && Number.isFinite(stopAt) && stopAt >= 0 ? Math.min(MAX_MINUTES, stopAt) : null,
	};
}

/**
 * The clock, in milliseconds since the epoch. For tests only: when CTX_SESSION_CLOCK_FILE names a
 * file, the clock is the seconds since the epoch that file holds, read at each call, so a test can
 * move a session's time on between two parts; the runner never sets it.
 */
function now(): number {
	const file = env.CTX_SESSION_CLOCK_FILE;
	if (file === undefined || file === "") return Date.now();
	const seconds = Number(readFileSync(file, "utf8").trim());
	if (!Number.isFinite(seconds)) throw new Error(`CTX_SESSION_CLOCK_FILE ${file} holds no number of seconds`);
	return seconds * 1000;
}

/**
 * The minutes left until `endsAt`, the second the session's time limit stops it, read from the
 * clock now, in tenths, from 0 to MAX_MINUTES; null when the session was given no end time.
 */
function minutesLeft(endsAt: number | undefined): number | null {
	if (endsAt === undefined) return null;
	const tenths = Math.floor((endsAt * 1000 - now()) / 6000);
	return Math.min(MAX_MINUTES, Math.max(0, tenths / 10));
}

/** A part as ctx_resolve returns it, its fields in the order the session reads them. */
function partJson(
	pointer: string,
	sha256: string,
	part: number,
	parts: number,
	minutes: number | null,
	stopAt: number | null,
	text: string,
): string {
	return JSON.stringify({ pointer, sha256, part, parts, minutes_left: minutes, stop_at_minutes: stopAt, text });
}

/**
 * `text`, ctx's answer to a resolve of `pointer` whose sha256 is `sha256`, cut into the texts of
 * parts that are each, as partJson writes them, within READ_LIMIT_BYTES; or undefined when a part's
 * other fields leave less than PART_TEXT_ROOM_BYTES for its text. Each part holds as much as fits,
 * its numbers given room as wide as `text.length` and MAX_MINUTES could need, so a part ends a
 * few bytes short of the limit. Each text ends at a whole code point, so the texts joined in order
 * are `text`, byte for byte.
 */
function cutIntoParts(pointer: string, sha256: string, text: string): string[] | undefined {
	// The bytes of a part whose text is empty, its numbers as wide as any part of `text` can have.
	const maxEnvelopeBytes = Buffer.byteLength(
		partJson(pointer, sha256, text.length, text.length, MAX_MINUTES, MAX_MINUTES, ""),
	);
	const textBudgetBytes = READ_LIMIT_BYTES - maxEnvelopeBytes;
	if (textBudgetBytes < PART_TEXT_ROOM_BYTES) return undefined;
	const texts: string[] = [];
	let start = 0;
	let end = 0;
	let used = 0;
	for (const character of text) {
		const size = jsonBytes(character);
		if (used + size > textBudgetBytes) {
			texts.push(text.slice(start, end));
			start = end;
			used = 0;
		}
		used += size;
		end += character.length;
	}
	texts.push(text.slice(start));
	return texts;
}

/**
 * An answer over READ_LIMIT_BYTES to a resolve of one pointer, kept whole as the texts of its
 * parts, with the sha256 of its text, how ctx exited and the answer's bytes.
 */
type LongAnswer = {
	readonly sha256: string;
	readonly exitCode: number;
	readonly bytes: number;
	readonly texts: readonly string[];
};

/**
 * Part `part` of `answer`, ctx's answer to a resolve of `pointer`, as ctx_resolve returns it: the
 * part's JSON, which says how many minutes are left until `time.endsAt`, read as it is returned,
 * and `time.stopAt`, with the part, the count and the answer's sha256 in its details too, and an
 * error when ctx's exit was.
 */
function partReply(pointer: string, answer: LongAnswer, part: number, time: SessionTime): ReadResult {
	const piece = answer.texts[part - 1];
	if (piece === undefined) {
		throw new Error(
			`the answer with sha256 ${answer.sha256} has ${answer.texts.length} parts; part ${part} is none of them`,
		);
	}
	const text = partJson(
		pointer,
		answer.sha256,
		part,
		answer.texts.length,
		minutesLeft(time.endsAt),
		time.stopAt,
		piece,
	);
	if (Buffer.byteLength(text) > READ_LIMIT_BYTES) {
		throw new Error(`ctx_resolve cut ${pointer}'s answer into a part over ${READ_LIMIT_BYTES} bytes`);
	}
	return {
		content: [{ type: "text", text }],
		details: {
			exitCode: answer.exitCode,
			bytes: answer.bytes,
			part,
			parts: answer.texts.length,
			sha256: answer.sha256,
		},
		isError: answer.exitCode !== 0,
	};
}

/**
 * The answers over READ_LIMIT_BYTES to a resolve of one pointer that this session read, each kept
 * whole under its pointer with the sha256 of its text, so every part the session asks for comes
 * from the answer it names. A pointer keeps only the answer of its newest read of that pointer
 * alone without thread: once a session reads it again that way, whether its answer comes back
 * whole, in parts or not at all, a part of the older answer is refused, and it reads the newer one
 * from part 1. A read of it among other pointers, or of its thread, keeps the answer. Only the
 * KEPT_ANSWERS newest answers are kept. Each part says how many minutes are left before the
 * session's time limit stops it, and the minutes a session of its kind needs after its last read
 * (`time`), so a session can stop reading parts in time to give its result line.
 */
class LongAnswers {
	readonly #answers = new Map<string, LongAnswer>();

	constructor(readonly time: SessionTime) {}

	/** Drops the answer kept for `pointer`, which the session reads again. */
	forget(pointer: string) {
		this.#answers.delete(pointer);
	}

	/**
	 * Refuses a part when the clock says fewer minutes are left than the session's stop threshold:
	 * a session that read on would be stopped at its time limit without its result line, and then
	 * none of its dispositions would be recorded. A session given no end time or no threshold is
	 * never refused.
	 */
	#refuseWhenShortOfTime() {
		const left = minutesLeft(this.time.endsAt);
		const stopAt = this.time.stopAt;
		if (left !== null && stopAt !== null && left < stopAt) {
			throw new Error(
				`${left} minutes left, under this session's ${stopAt}: stop reading this message's parts, give it ` +
					"no disposition unless you have read every part of one answer (one sha256) and written all its " +
					"records, name it in your report, and end with your result line.",
			);
		}
	}

	/**
	 * Keeps `run`, ctx's answer to a resolve of `pointer` alone, and returns its part 1; or refuses
	 * it, as a read tool refuses an answer over the limit, when the pointer leaves a part too little
	 * room for text, or when too few minutes are left. The caller dropped the answer kept for
	 * `pointer` (forget) before ctx ran.
	 */
	first(pointer: string, run: CtxRun): ReadResult {
		this.#refuseWhenShortOfTime();
		const text = answerText(run.stdout);
		const sha256 = createHash("sha256").update(text, "utf8").digest("hex");
		const texts = cutIntoParts(pointer, sha256, text);
		if (texts === undefined) {
			return tooLongReply(
				"ctx_resolve",
				run,
				"Its pointer leaves a part too little room to return it in parts.",
			);
		}
		for (const kept of this.#answers.keys()) {
			if (this.#answers.size < KEPT_ANSWERS) break;
			this.#answers.delete(kept);
		}
		const answer: LongAnswer = { sha256, exitCode: run.exitCode, bytes: run.stdout.byteLength, texts };
		this.#answers.set(pointer, answer);
		return partReply(pointer, answer, 1, this.time);
	}

	/**
	 * Part `part` of the answer to `pointer` whose sha256 is `sha256`, which must be kept, unless too
	 * few minutes are left.
	 */
	part(pointer: string, sha256: string, part: number): ReadResult {
		this.#refuseWhenShortOfTime();
		const answer = this.#answers.get(pointer);
		if (answer === undefined || answer.sha256 !== sha256) {
			throw new Error(
				`no answer with sha256 ${sha256} is kept for ${pointer}: the message was read again since, ` +
					`${KEPT_ANSWERS} other answers were read in parts since, or it was never read in parts ` +
					"here. Read it again from part 1: ask with this pointer alone, no part and no sha256, then ask " +
					"for each later part with the sha256 that part 1 names.",
			);
		}
		return partReply(pointer, answer, part, this.time);
	}
}

/**
 * Runs one `ctx --json` write: a failure comes back as ctx's envelope, whose error.message the job
 * log reads (a timeout among them), and a success with its per-record change evidence.
 */
async function ctx(args: string[], input: string | undefined, signal: AbortSignal | undefined) {
	const child = Bun.spawn(["ctx", "--json", ...args], {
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
	const changes: unknown = JSON.parse(stdout)?.data?.changes;
	if (!Array.isArray(changes)) {
		throw new Error(`ctx ${args.slice(0, 2).join(" ")} returned no per-record change evidence`);
	}
	return {
		content: [{ type: "text" as const, text: text || "ok" }],
		details: { exitCode: code, changes },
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
		return ctx(["record", "rm", "--", path], undefined, signal);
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
		);
	} finally {
		await rm(directory, { recursive: true, force: true });
	}
}

export default function (pi: ExtensionAPI) {
	const z = pi.zod;
	// Each session is an omp process of its own (run-cycle.sh), which calls this function once, so
	// the answers kept here are that session's alone.
	const longAnswers = new LongAnswers(sessionTime());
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
				);
			return ctx(["record", "put", "--batch", "-"], JSON.stringify(params.records), signal);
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
			"<pointer>…`. With thread, the messages of each pointer's thread the eligibility rule keeps; " +
			"with newest too, only its newest messages, and omitted_messages counts the rest. A thread " +
			"with no message but dropped_messages means the store holds that many messages of it and the " +
			"rule keeps none; live_error beside it means the live read of the thread failed too, so its " +
			"source may hold messages the store has not fetched yet. " +
			"It returns ctx's JSON answer whole. An " +
			`answer over ${READ_LIMIT_BYTES} bytes to one pointer without thread comes back in parts: ` +
			"each part is JSON, {pointer, sha256, part, parts, minutes_left, stop_at_minutes, text}, and the " +
			"texts of parts 1 to parts, joined in that order, are ctx's whole JSON answer, whose sha256 that " +
			"is. minutes_left is how many minutes are left before the session's time limit stops it, read as " +
			"the part is returned; stop_at_minutes is how many a session of its kind needs after its last read " +
			"to finish; each is null when the session was given none. A part asked for, part 1 or a part " +
			"read again among them, when fewer minutes are left than stop_at_minutes is refused: stop reading " +
			"that message's parts, give it no disposition unless you have read every part of one answer (one " +
			"sha256) and written all its records, name it, and end with your result line. Ask for each later " +
			"part, or a part again, with the same one pointer, part and that sha256: every part comes from " +
			"the one answer the tool keeps for this session, and ctx is not asked again. Reading the pointer " +
			"again drops that answer, so a part of it is refused, and the tool keeps only the " +
			`${KEPT_ANSWERS} newest answers read in parts. An answer over ${READ_LIMIT_BYTES} bytes to ` +
			"several pointers or to a thread is refused: the tool returns none of it and says what to ask instead.",
		parameters: z.object({
			pointers: z
				.array(z.string().min(1).max(POINTER_CHARACTERS))
				.min(1)
				.max(50)
				.describe(`The pointers to read, such as echo:C0EXAMPLE01/1, each at most ${POINTER_CHARACTERS} characters`),
			thread: z.boolean().optional().describe("Read the messages of each pointer's thread the eligibility rule keeps"),
			newest: z
				.number()
				.int()
				.min(1)
				.max(1000)
				.optional()
				.describe("With thread: read only this many of the newest messages of each thread"),
			part: z
				.number()
				.int()
				.min(1)
				.optional()
				.describe("With sha256: the part of a long answer to return, such as 2 for the second"),
			sha256: digest.optional().describe("With part: the sha256 that part 1 of the long answer names"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: async (_id, params, signal) => {
			if (params.newest !== undefined && params.thread !== true) throw new Error("newest needs thread");
			const [pointer, ...others] = params.pointers;
			const single = pointer !== undefined && others.length === 0 && params.thread !== true;
			if (params.part !== undefined || params.sha256 !== undefined) {
				if (params.part === undefined || params.sha256 === undefined) {
					throw new Error("part and sha256 go together: name the sha256 that part 1 of the answer names");
				}
				if (!single) throw new Error("a part is of an answer to one pointer without thread");
				return longAnswers.part(pointer, params.sha256, params.part);
			}
			const argv = [
				"resolve",
				...(params.thread ? ["--thread"] : []),
				...(params.newest !== undefined ? ["--newest", String(params.newest)] : []),
				"--",
				...params.pointers,
			];
			if (single) longAnswers.forget(pointer);
			const run = await runCtx(argv, signal);
			if (single && run.stdout.byteLength > READ_LIMIT_BYTES) return longAnswers.first(pointer, run);
			return readReply("ctx_resolve", argv, run);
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
		description:
			"Find the records that mention an entity: `ctx --json dossier [--named] -- <entity>`. named lists only the records whose name or one of whose aliases is the entity." +
			whole,
		parameters: z.object({
			entity: z.string().describe("The person, project or other entity to look for"),
			named: z
				.boolean()
				.optional()
				.describe("List only the records whose name or one of whose aliases is the entity, each with its path, type, name, aliases and any emails it lists"),
		}),
		approval: "read",
		loadMode: "essential",
		execute: (_id, params, signal) =>
			readCtx("ctx_dossier", ["dossier", ...(params.named ? ["--named"] : []), "--", params.entity], signal),
	});
}
