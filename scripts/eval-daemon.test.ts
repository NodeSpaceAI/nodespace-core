import { beforeEach, describe, expect, test } from "bun:test";
import { parseArgs, readyLines, runDaemonCommand, type DaemonDeps } from "./eval-daemon";

const DAEMON = { home: "/tmp/h", socket: "/tmp/h/daemon.sock", log: "/tmp/h/daemon.log" };

describe("parseArgs", () => {
  test("takes one suite", () => {
    expect(parseArgs(["routing"])).toBe("routing");
  });

  test("refuses no suite, an unknown suite and extra arguments", () => {
    expect(parseArgs([])).toContain("usage:");
    expect(parseArgs(["nope"])).toContain('unknown suite "nope"');
    expect(parseArgs(["routing", "--only", "a"])).toContain("usage:");
  });
});

describe("readyLines", () => {
  test("names the socket and the chat ask line", () => {
    const text = readyLines("routing", DAEMON, "/bin/nodespace", "m").join("\n");
    expect(text).toContain(`socket: ${DAEMON.socket}`);
    expect(text).toContain(`NODESPACE_SOCKET=${DAEMON.socket}`);
    expect(text).toContain("bun run chat ask");
  });
});

describe("runDaemonCommand", () => {
  let events: string[];
  let stopNow: () => void;

  function deps(over: Partial<DaemonDeps> = {}): DaemonDeps {
    return {
      refusals: () => [],
      reapStale: () => events.push("reap"),
      acquire: async () => {
        events.push("acquire");
        return { held: true, lastHolder: null, release: () => events.push("release") };
      },
      makeHome: () => "/tmp/h",
      start: () => {
        events.push("start");
        return DAEMON;
      },
      seed: () => events.push("seed"),
      stop: () => events.push("stop"),
      cleanHome: () => events.push("clean"),
      untilStopped: () => new Promise<void>((resolve) => (stopNow = resolve)),
      log: (line) => events.push(`log:${line.split("\n")[0]}`),
      ...over,
    };
  }

  beforeEach(() => {
    events = [];
  });

  test("starts, seeds, prints the line, holds until stopped, then releases in order", async () => {
    const done = runDaemonCommand("routing", "/c", "m", deps());
    await Bun.sleep(10);
    expect(events).toContain("seed");
    expect(events).not.toContain("stop");
    expect(events.some((e) => e.includes("daemon ready"))).toBe(true);
    stopNow();
    expect(await done).toBe(0);
    expect(events.filter((e) => !e.startsWith("log:"))).toEqual(["acquire", "reap", "start", "seed", "stop", "clean", "release"]);
  });

  test("a refusal starts nothing and takes no lock", async () => {
    const code = await runDaemonCommand("routing", "/c", "m", deps({ refusals: () => ["refused"] }));
    expect(code).toBe(2);
    expect(events).toEqual(["log:refused"]);
  });

  test("a failed seed stops the daemon and releases the lock", async () => {
    const code = await runDaemonCommand(
      "routing",
      "/c",
      "m",
      deps({
        seed: () => {
          throw new Error("seed failed");
        },
      }),
    );
    expect(code).toBe(2);
    expect(events.filter((e) => !e.startsWith("log:"))).toEqual(["acquire", "reap", "start", "stop", "clean", "release"]);
  });
});
