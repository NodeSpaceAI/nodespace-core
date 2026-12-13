import { describe, expect, test } from "bun:test";
import { nodeIdsIn, propertiesToWrite, reasonOf, type Run, recordLandedCommit, withCommit } from "./record-landed-commit";

const A = "3fa8633b-3657-46e1-9b64-9f368fa63892";
const B = "d7867262-ab8b-49c2-9390-3030f804460e";

describe("nodeIdsIn", () => {
  test("finds each id once, lowercased, in order", () => {
    expect(nodeIdsIn(`Task (${A.toUpperCase()}) and ${B}, again ${A}`)).toEqual([A, B]);
  });
  test("finds none in a body without ids", () => {
    expect(nodeIdsIn("Closes #12")).toEqual([]);
  });
});

describe("withCommit", () => {
  const c = { title: "Landed change", url: "https://github.com/o/r/commit/abc" };
  test("starts a list", () => expect(withCommit(undefined, c)).toEqual([c]));
  test("keeps earlier commits", () => {
    const old = { title: "Old", url: "https://github.com/o/r/commit/def" };
    expect(withCommit([old], c)).toEqual([old, c]);
  });
  test("does not repeat a recorded commit", () => expect(withCommit([c], c)).toEqual([c]));
});

describe("recordLandedCommit", () => {
  const ISSUE = "3fa8633b-3657-46e1-9b64-9f368fa63892";
  const TASK = "98d6a75c-ff14-4499-a637-13c799866b1a";
  const GONE = "00000000-0000-0000-0000-000000000000";
  const ok = (stdout: string) => ({ ok: true, stdout, stderr: "" });
  const bad = (stderr: string) => ({ ok: false, stdout: "", stderr });
  const noSleep = async () => {};

  /** A runner answering as gh and nodespace would; `calls` collects every command run. */
  function fake(opts: { body: string; merge?: string | null; daemonDown?: boolean; updateFails?: string }): { exec: Run; calls: string[][] } {
    const calls: string[][] = [];
    const exec: Run = async (command) => {
      calls.push(command);
      if (command[0] === "gh") {
        const mergeCommit = opts.merge === null ? null : { oid: opts.merge ?? "abc123" };
        return ok(JSON.stringify({ title: "Landed change", url: "https://github.com/o/r/pull/9", body: opts.body, mergeCommit }));
      }
      if (opts.daemonDown) return bad("Error: could not connect to nodespaced");
      const [, group, verb, id] = command;
      if (group === "schema") return ok(JSON.stringify({ fields: id === "issue" ? [{ name: "commits" }] : [{ name: "status" }] }));
      if (verb === "batch-get") {
        const asked = command[4];
        if (asked === GONE) return ok(JSON.stringify({ count: 0, nodes: [], not_found: [GONE] }));
        const node = { id: asked, node_type: asked === ISSUE ? "issue" : "task", version: 4, properties: { status: "in_review" } };
        return ok(JSON.stringify({ count: 1, nodes: [node], not_found: [] }));
      }
      return opts.updateFails ? bad(opts.updateFails) : ok("");
    };
    return { exec, calls };
  }

  test("records the commit and pull request on an issue, with the version it read", async () => {
    const { exec, calls } = fake({ body: `Task ${ISSUE}` });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(outcome.recorded).toEqual([ISSUE]);
    expect(outcome.failed).toEqual([]);
    const update = calls.find((c) => c[2] === "update");
    expect(update?.slice(0, 6)).toEqual(["nodespace", "node", "update", ISSUE, "--version", "4"]);
    expect(JSON.parse(update?.[7] ?? "{}")).toEqual({
      commits: [{ title: `Landed change (${"#"}9)`, url: "https://github.com/o/r/commit/abc123" }],
      pull_request: { title: "Landed change", url: "https://github.com/o/r/pull/9" },
    });
  });

  test("credits an issue the description does not name when it is passed in, once", async () => {
    const { exec, calls } = fake({ body: `Task ${ISSUE}` });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep, [ISSUE.toUpperCase()]);
    expect(outcome.recorded).toEqual([ISSUE]);
    expect(calls.filter((c) => c[2] === "update")).toHaveLength(1);
    const other = await recordLandedCommit(9, "o/r", fake({ body: "No ids" }).exec, noSleep, [ISSUE]);
    expect(other.recorded).toEqual([ISSUE]);
  });

  test("skips a task and a missing node without a word", async () => {
    const { exec, calls } = fake({ body: `${TASK} and ${GONE}` });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(outcome.recorded).toEqual([]);
    expect(outcome.failed).toEqual([]);
    expect(calls.some((c) => c[2] === "update")).toBe(false);
  });

  test("reports each named node when NodeSpace cannot be reached", async () => {
    const { exec } = fake({ body: `${ISSUE} ${TASK}`, daemonDown: true });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(outcome.failed.map((f) => f.id)).toEqual([ISSUE, TASK]);
    expect(outcome.failed[0].reason).toContain("could not connect");
    expect(outcome.commit?.url).toBe("https://github.com/o/r/commit/abc123");
  });

  test("reports a refused write, such as a concurrent edit, and goes on to the next issue", async () => {
    const { exec } = fake({ body: `${ISSUE}`, updateFails: "Version conflict" });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(outcome.recorded).toEqual([]);
    expect(outcome.failed).toEqual([{ id: ISSUE, reason: "Version conflict" }]);
  });

  test("reports the daemon's cause instead of a bare RPC wrapper when an update fails", async () => {
    const stderr =
      "Error: UpdateNode RPC failed\n\nCaused by:\n    FailedPrecondition: Play rule 'require-commit-link' (play p1) rejected the write: missing url";
    const { exec } = fake({ body: `${ISSUE}`, updateFails: stderr });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(outcome.failed).toHaveLength(1);
    expect(outcome.failed[0].reason).toContain("Play rule 'require-commit-link'");
    expect(outcome.failed[0].reason).not.toContain("UpdateNode RPC failed");
  });

  test("reports, after retrying, a merge commit GitHub does not show", async () => {
    const { exec, calls } = fake({ body: ISSUE, merge: null });
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(calls.filter((c) => c[0] === "gh")).toHaveLength(5);
    expect(outcome.failed).toHaveLength(1);
    expect(outcome.failed[0].reason).toContain("merge commit of #9");
  });

  test("a command that returns something unparsable fails that node only", async () => {
    const exec: Run = async (command) => (command[0] === "gh" ? fake({ body: `${GONE} ${ISSUE}` }).exec(command) : ok("not json"));
    const outcome = await recordLandedCommit(9, "o/r", exec, noSleep);
    expect(outcome.failed.map((f) => f.id)).toEqual([GONE, ISSUE]);
  });
});

describe("propertiesToWrite", () => {
  const commit = { title: "Landed change", url: "https://github.com/o/r/commit/abc" };
  const pr = { title: "Landed change", url: "https://github.com/o/r/pull/1" };
  test("adds the commit and fills an empty pull request", () => {
    expect(propertiesToWrite({ status: "in_review" }, commit, pr)).toEqual({ commits: [commit], pull_request: pr });
  });
  test("keeps an existing pull request and earlier commits", () => {
    const old = { title: "Old", url: "https://github.com/o/r/commit/def" };
    expect(propertiesToWrite({ commits: [old], pull_request: { title: "x", url: "u" } }, commit, pr)).toEqual({ commits: [old, commit] });
  });
  test("never writes the status", () => {
    expect(propertiesToWrite({ status: "in_review" }, commit, pr)).not.toHaveProperty("status");
  });
  test("writes nothing when the commit and pull request are already there", () => {
    expect(propertiesToWrite({ commits: [commit], pull_request: pr }, commit, pr)).toBeNull();
  });
});

describe("reasonOf", () => {
  test("drops an RPC failed wrapper and returns the daemon's Caused by message", () => {
    const stderr =
      "Error: UpdateNode RPC failed\n\nCaused by:\n" +
      "    FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play 95796b4d) rejected the write: unchecked item.";
    expect(reasonOf({ stdout: "", stderr })).toBe(
      "FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play 95796b4d) rejected the write: unchecked item."
    );
  });

  test("keeps a non-RPC head together with a numbered anyhow cause chain", () => {
    const stderr =
      "Error: Could not connect to nodespaced at /tmp/daemon.sock.\n" +
      "Is the daemon running?\n\n" +
      "Caused by:\n" +
      "    0: transport error\n" +
      "    1: No such file or directory (os error 2)";
    expect(reasonOf({ stdout: "", stderr })).toBe(
      "Error: Could not connect to nodespaced at /tmp/daemon.sock.: transport error: No such file or directory (os error 2)"
    );
  });

  test("joins continuation lines of a single cause without misreading leading numbers", () => {
    const stderr =
      "Error: UpdateNode RPC failed\n\nCaused by:\n" +
      "    FailedPrecondition: Play rule 'r' rejected:\n" +
      "    1: first criterion is unchecked";
    expect(reasonOf({ stdout: "", stderr })).toBe(
      "FailedPrecondition: Play rule 'r' rejected: 1: first criterion is unchecked"
    );
  });

  test("stops before a Stack backtrace heading from RUST_BACKTRACE=1", () => {
    const stderr =
      "Error: UpdateNode RPC failed\n\nCaused by:\n" +
      "    FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play p1) rejected: unchecked item\n\n" +
      "Stack backtrace:\n" +
      "   0: std::backtrace::Backtrace::create\n" +
      "   1: nodespace_cli::main";
    expect(reasonOf({ stdout: "", stderr })).toBe(
      "FailedPrecondition: Play rule 'reject-done-with-an-unchecked-criterion' (play p1) rejected: unchecked item"
    );
  });

  test("returns the first non-empty line without Caused by, falling back to stdout or no output", () => {
    expect(reasonOf({ stdout: "", stderr: "Could not connect\nmore detail" })).toBe("Could not connect");
    expect(reasonOf({ stdout: "stdout error\n", stderr: "   \n" })).toBe("stdout error");
    expect(reasonOf({ stdout: "  ", stderr: "\n" })).toBe("no output");
  });
});
