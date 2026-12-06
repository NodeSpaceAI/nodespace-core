import { describe, expect, test } from "bun:test";
import { nodeIdsIn, propertiesToWrite, withCommit } from "./record-landed-commit";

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
