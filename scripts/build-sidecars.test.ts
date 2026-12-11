// Covers the profile-flag logic in scripts/build-sidecars.ts. The script's
// own build (cargo build + cp + chmod) is behind `import.meta.main`, so
// importing it here runs nothing -- this exercises only the pure flag-array
// logic, not a real multi-minute cargo build.
import { describe, expect, test } from "bun:test";
import { cargoProfileFlags, completionMessage } from "./build-sidecars";

describe("cargoProfileFlags", () => {
  test("debug contributes zero flags", () => {
    // The regression this guards: a bare '--debug' -> '' string interpolated
    // into Bun's `$` template becomes a literal empty argument, which cargo
    // rejects ("unexpected argument ''"). An empty array must contribute
    // zero arguments instead.
    expect(cargoProfileFlags(true)).toEqual([]);
  });

  test("release contributes exactly --release", () => {
    expect(cargoProfileFlags(false)).toEqual(["--release"]);
  });
});

describe("completionMessage", () => {
  const binDir = "/repo/packages/desktop-app/src-tauri/binaries";
  const text = completionMessage(binDir).join("\n");

  test("names no launchctl command for a daemon", () => {
    // `app.nodespace.daemon` is the installed app's job, serving the user's
    // live data; the binaries just built are not the ones it runs, so a
    // restart command for it disrupts that daemon and changes nothing.
    expect(text).not.toContain("launchctl");
    expect(text).not.toContain("app.nodespace.daemon");
  });

  test("names where the binaries went and what picks them up", () => {
    expect(text).toContain(binDir);
    expect(text).toContain("~/.nodespace/bin-dev");
    expect(text).toContain("next launch");
  });
});
