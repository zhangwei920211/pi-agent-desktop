import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { copyFile, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path, { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const rootDir = join(dirname(fileURLToPath(import.meta.url)), "..");

async function stageSentinelLauncher(t) {
  const dir = await mkdtemp(join(os.tmpdir(), "honey-launcher-isolation-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const markerPath = join(dir, "server-executed.marker");
  await copyFile(join(rootDir, "desktop", "server-launcher.cjs"), join(dir, "desktop-server.cjs"));
  await writeFile(
    join(dir, "server.js"),
    `require("node:fs").writeFileSync(${JSON.stringify(markerPath)}, "ran");\nprocess.exit(0);\n`,
  );
  return { dir, markerPath };
}

function runStagedLauncher(dir, envOverrides) {
  const cleanEnv = { ...process.env };
  delete cleanEnv.PI_CODING_AGENT_DIR;
  delete cleanEnv.PI_CODING_AGENT_SESSION_DIR;
  delete cleanEnv.HONEY_REQUIRE_ISOLATED_AGENT_DIR;
  delete cleanEnv.NODE_ENV;

  return spawnSync(process.execPath, [join(dir, "desktop-server.cjs")], {
    env: {
      ...cleanEnv,
      PI_WEB_PARENT_PID: String(process.pid),
      ...envOverrides,
    },
    encoding: "utf8",
    timeout: 15_000,
  });
}

test("rejects missing or blank PI_CODING_AGENT_DIR under Honey isolation mode and production", async (t) => {
  for (const envOverrides of [
    { HONEY_REQUIRE_ISOLATED_AGENT_DIR: "1" },
    { NODE_ENV: "production", PI_CODING_AGENT_DIR: "   " },
  ]) {
    const { dir, markerPath } = await stageSentinelLauncher(t);
    const result = runStagedLauncher(dir, envOverrides);
    assert.notEqual(result.status, 0, `expected non-zero exit for ${JSON.stringify(envOverrides)}`);
    assert.match(result.stderr, /\[Honey\].*PI_CODING_AGENT_DIR/i);
    assert.equal(existsSync(markerPath), false, "sentinel server.js must not run when rejected");
  }
});

test("unconditionally rejects legacy ~/.pi agent directories including traversal", async (t) => {
  const home = os.homedir();
  const blockedCandidates = [
    join(home, ".pi"),
    join(home, ".pi", "agent"),
    join(home, ".pi", "agent", "..", "nested"),
  ];
  if (process.platform === "win32") {
    blockedCandidates.push(join(home, ".PI", "Agent"));
  }

  for (const candidate of blockedCandidates) {
    const { dir, markerPath } = await stageSentinelLauncher(t);
    const result = runStagedLauncher(dir, { PI_CODING_AGENT_DIR: candidate });
    assert.notEqual(result.status, 0, `expected rejection for legacy path: ${candidate}`);
    assert.match(result.stderr, /\[Honey\].*\.pi/i);
    assert.equal(existsSync(markerPath), false, `server.js must not run for ${candidate}`);
  }
});

test("allows an isolated Honey PI_CODING_AGENT_DIR in production and strict mode (negative control)", async (t) => {
  const { dir, markerPath } = await stageSentinelLauncher(t);
  const isolatedDir = join(dir, "Honey", "pi-agent");
  const result = runStagedLauncher(dir, {
    NODE_ENV: "production",
    HONEY_REQUIRE_ISOLATED_AGENT_DIR: "1",
    PI_CODING_AGENT_DIR: isolatedDir,
  });

  assert.equal(result.status, 0, result.stderr);
  assert.equal(existsSync(markerPath), true, "sentinel server.js should execute for compliant dir");
});

test("buildIsolatedDevEnv strips inherited Pi/Node env vars and injects isolated Honey dirs", async (t) => {
  const tempAppData = await mkdtemp(join(os.tmpdir(), "honey-dev-appdata-"));
  t.after(() => rm(tempAppData, { recursive: true, force: true }));

  const { buildIsolatedDevEnv, resolveHoneyDataRoot, resolveHoneyDevAgentDir } = await import(
    "../scripts/desktop-dev.mjs"
  );
  const token = "a".repeat(64);
  const hostileBaseEnv = {
    PATH: process.env.PATH,
    APPDATA: tempAppData,
    PI_CODING_AGENT_DIR: join(os.homedir(), ".pi", "agent"),
    PI_CODING_AGENT_SESSION_DIR: "bad-session-dir",
    PI_PACKAGE_DIR: "bad-package-dir",
    NODE_OPTIONS: "--inspect",
  };

  const env = buildIsolatedDevEnv(hostileBaseEnv, token, {
    platform: "win32",
    homeDir: "C:\\Users\\honey-tester",
  });

  const expectedDataRoot = path.win32.join(tempAppData, "Honey");
  assert.equal(
    resolveHoneyDataRoot(hostileBaseEnv, "win32", "C:\\Users\\honey-tester"),
    expectedDataRoot,
  );
  assert.equal(
    resolveHoneyDevAgentDir(hostileBaseEnv, "win32", "C:\\Users\\honey-tester"),
    path.win32.join(expectedDataRoot, "pi-agent"),
  );
  assert.equal(env.PI_PACKAGE_DIR, undefined);
  assert.equal(env.NODE_OPTIONS, undefined);
  assert.equal(env.HONEY_APP_DATA_DIR, expectedDataRoot);
  assert.equal(env.PI_CODING_AGENT_DIR, path.win32.join(tempAppData, "Honey", "pi-agent"));
  assert.equal(env.PI_CODING_AGENT_SESSION_DIR, path.win32.join(env.PI_CODING_AGENT_DIR, "sessions"));
  assert.equal(env.HONEY_REQUIRE_ISOLATED_AGENT_DIR, "1");
  assert.equal(env.PI_DESKTOP_API_TOKEN, token);
});

test("resolveHoneyDataRoot and resolveHoneyDevAgentDir align Windows and POSIX roots with optional override", async () => {
  const { buildIsolatedDevEnv, resolveHoneyDataRoot, resolveHoneyDevAgentDir } = await import(
    "../scripts/desktop-dev.mjs"
  );

  assert.equal(
    resolveHoneyDataRoot({}, "win32", "C:\\Users\\alice"),
    "C:\\Users\\alice\\AppData\\Roaming\\Honey",
  );
  assert.equal(
    resolveHoneyDevAgentDir({}, "win32", "C:\\Users\\alice"),
    "C:\\Users\\alice\\AppData\\Roaming\\Honey\\pi-agent",
  );
  assert.equal(
    resolveHoneyDataRoot({}, "linux", "/home/alice"),
    "/home/alice/.local/share/honey",
  );
  assert.equal(
    resolveHoneyDevAgentDir({}, "linux", "/home/alice"),
    "/home/alice/.local/share/honey/pi-agent",
  );

  const overrideEnv = { HONEY_APP_DATA_DIR: "/custom/honey-root" };
  assert.equal(resolveHoneyDataRoot(overrideEnv, "linux", "/home/alice"), "/custom/honey-root");
  assert.equal(
    resolveHoneyDevAgentDir(overrideEnv, "linux", "/home/alice"),
    "/custom/honey-root/pi-agent",
  );
  const isolatedPosix = buildIsolatedDevEnv(overrideEnv, "b".repeat(64), {
    platform: "linux",
    homeDir: "/home/alice",
  });
  assert.equal(isolatedPosix.HONEY_APP_DATA_DIR, "/custom/honey-root");
  assert.equal(isolatedPosix.PI_CODING_AGENT_DIR, "/custom/honey-root/pi-agent");
});
