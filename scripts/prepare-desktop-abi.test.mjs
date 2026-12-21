import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  EXPECTED_NODE_MAJOR,
  EXPECTED_NODE_MODULE_VERSION,
  HONEY_CUA_DRIVER_PATH_ENV,
  assertNodePtyAbiCompatible,
  bundleSidecarBinaries,
  resolveCuaDriverSource,
  windowsBuildEnv,
} from "./prepare-desktop.mjs";

const rootDir = dirname(dirname(fileURLToPath(import.meta.url)));

test("Windows build workers resolve only their temporary profile", { skip: process.platform !== "win32" }, async () => {
  const home = await mkdtemp(join(tmpdir(), "honey-profile-"));
  try {
    const parent = { ...process.env, UserProfile: "stale", LocalAppData: "stale" };
    const env = windowsBuildEnv(parent, home);
    const child = spawnSync(process.execPath, ["-p", "require('node:os').homedir()"], { env, encoding: "utf8" });
    assert.equal(child.status, 0, child.stderr);
    assert.equal(child.stdout.trim(), home);
    assert.equal(env.LOCALAPPDATA, join(home, "AppData", "Local"));
    assert.equal(env.PI_AGENT_HOME, home);
    assert.equal(parent.UserProfile, "stale");
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});

test("accepts Node 24 LTS with matching NODE_MODULE_VERSION 137 and prebuild", async () => {
  assert.equal(EXPECTED_NODE_MAJOR, 24);
  assert.equal(EXPECTED_NODE_MODULE_VERSION, 137);

  const ptyDir = await mkdtemp(join(tmpdir(), "honey-node-pty-ok-"));
  try {
    const prebuildDir = join(ptyDir, "prebuilds", "win32-x64");
    await mkdir(prebuildDir, { recursive: true });
    await writeFile(join(prebuildDir, "pty.node"), "stub");

    const result = assertNodePtyAbiCompatible({
      nodeVersion: "24.11.0",
      modulesVersion: "137",
      platform: "win32",
      arch: "x64",
      ptyPackageDir: ptyDir,
    });

    assert.deepEqual(result, {
      nodeMajor: 24,
      modulesVersion: 137,
      targetPrebuild: "win32-x64",
    });
  } finally {
    await rm(ptyDir, { recursive: true, force: true });
  }
});

test("rejects Node v26 ABI mismatch before packaging", () => {
  assert.throws(
    () =>
      assertNodePtyAbiCompatible({
        nodeVersion: "26.13.0",
        modulesVersion: "141",
        platform: "win32",
        arch: "x64",
      }),
    /Node 24 LTS.*137/i,
  );
});

test("rejects Node v22 ABI mismatch before packaging", () => {
  assert.throws(
    () =>
      assertNodePtyAbiCompatible({
        nodeVersion: "22.19.0",
        modulesVersion: "127",
        platform: "win32",
        arch: "x64",
      }),
    /Node 24 LTS.*137/i,
  );
});

test("rejects missing node-pty native prebuild for target platform", async () => {
  const ptyDir = await mkdtemp(join(tmpdir(), "honey-node-pty-missing-"));
  try {
    assert.throws(
      () =>
        assertNodePtyAbiCompatible({
          nodeVersion: "24.11.0",
          modulesVersion: "137",
          platform: "win32",
          arch: "x64",
          ptyPackageDir: ptyDir,
        }),
      /node-pty.*win32-x64/i,
    );
  } finally {
    await rm(ptyDir, { recursive: true, force: true });
  }
});

test("prepare-desktop.mjs fails fast when host Node is not Node 24 LTS", (t) => {
  if (Number.parseInt(process.versions.node, 10) === EXPECTED_NODE_MAJOR) {
    t.skip("Host runtime is already Node 24 LTS");
    return;
  }

  const result = spawnSync(process.execPath, [join(rootDir, "scripts", "prepare-desktop.mjs")], {
    cwd: rootDir,
    encoding: "utf8",
  });

  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /Node 24 LTS/i);
  assert.match(result.stderr, /137/);
});

test("resolveCuaDriverSource enforces deterministic priority order and sibling UIA helper", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "honey-cua-resolve-"));
  t.after(() => rm(root, { recursive: true, force: true }));

  const envBinDir = join(root, "env-bin");
  const workspaceRoot = join(root, "cua");
  const releaseDir = join(workspaceRoot, "rust", "target", "release");
  const debugDir = join(workspaceRoot, "rust", "target", "debug");
  const localAppData = join(root, "local-appdata");
  const localInstallDir = join(localAppData, "Programs", "Cua", "cua-driver", "bin");
  const pathBinDir = join(root, "path-bin");

  await Promise.all([
    mkdir(envBinDir, { recursive: true }),
    mkdir(releaseDir, { recursive: true }),
    mkdir(debugDir, { recursive: true }),
    mkdir(localInstallDir, { recursive: true }),
    mkdir(pathBinDir, { recursive: true }),
  ]);

  // Plant a distractor on PATH that must never be picked up.
  await writeFile(join(pathBinDir, "cua-driver.exe"), "path-only");
  const baseEnv = { PATH: pathBinDir, LOCALAPPDATA: localAppData };

  // 4th tier: LocalAppData installed binary (no sibling UIA helper yet)
  const localExe = join(localInstallDir, "cua-driver.exe");
  await writeFile(localExe, "local-driver");
  assert.deepEqual(
    resolveCuaDriverSource({
      env: baseEnv,
      platform: "win32",
      workspaceCuaRoot: workspaceRoot,
    }),
    {
      driverExe: localExe,
      uiaHelperExe: null,
      source: "installed_local_appdata",
    },
  );

  // 3rd tier: Workspace debug beats LocalAppData
  const debugExe = join(debugDir, "cua-driver.exe");
  await writeFile(debugExe, "debug-driver");
  assert.deepEqual(
    resolveCuaDriverSource({
      env: baseEnv,
      platform: "win32",
      workspaceCuaRoot: workspaceRoot,
    }),
    {
      driverExe: debugExe,
      uiaHelperExe: null,
      source: "workspace_debug",
    },
  );

  // 2nd tier: Workspace release beats debug and picks up sibling cua-driver-uia.exe
  const releaseExe = join(releaseDir, "cua-driver.exe");
  const releaseUia = join(releaseDir, "cua-driver-uia.exe");
  await writeFile(releaseExe, "release-driver");
  await writeFile(releaseUia, "release-uia");
  assert.deepEqual(
    resolveCuaDriverSource({
      env: baseEnv,
      platform: "win32",
      workspaceCuaRoot: workspaceRoot,
    }),
    {
      driverExe: releaseExe,
      uiaHelperExe: releaseUia,
      source: "workspace_release",
    },
  );

  // 1st tier: HONEY_CUA_DRIVER_PATH override beats everything
  const overrideExe = join(envBinDir, "cua-driver.exe");
  const overrideUia = join(envBinDir, "cua-driver-uia.exe");
  await writeFile(overrideExe, "env-driver");
  await writeFile(overrideUia, "env-uia");
  assert.deepEqual(
    resolveCuaDriverSource({
      env: { ...baseEnv, [HONEY_CUA_DRIVER_PATH_ENV]: overrideExe },
      platform: "win32",
      workspaceCuaRoot: workspaceRoot,
    }),
    {
      driverExe: overrideExe,
      uiaHelperExe: overrideUia,
      source: "env_override",
    },
  );
});

test("resolveCuaDriverSource and bundleSidecarBinaries fail fast when binary is missing", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "honey-cua-missing-"));
  t.after(() => rm(root, { recursive: true, force: true }));

  const pathBinDir = join(root, "path-bin");
  await mkdir(pathBinDir, { recursive: true });
  await writeFile(join(pathBinDir, "cua-driver.exe"), "path-only");

  assert.throws(
    () =>
      resolveCuaDriverSource({
        env: { PATH: pathBinDir, LOCALAPPDATA: join(root, "missing-local") },
        platform: "win32",
        workspaceCuaRoot: join(root, "missing-cua"),
      }),
    /PATH lookup forbidden/i,
  );

  const missingOverride = join(root, "nonexistent", "cua-driver.exe");
  assert.throws(
    () =>
      resolveCuaDriverSource({
        env: { [HONEY_CUA_DRIVER_PATH_ENV]: missingOverride },
        platform: "win32",
        workspaceCuaRoot: join(root, "missing-cua"),
      }),
    /HONEY_CUA_DRIVER_PATH.*missing/i,
  );

  await assert.rejects(
    () =>
      bundleSidecarBinaries({
        destDir: join(root, "resources-bin"),
        env: { PATH: pathBinDir },
        platform: "win32",
        workspaceCuaRoot: join(root, "missing-cua"),
        localInstallDir: join(root, "missing-install"),
      }),
    /Missing cua-driver sidecar binary/i,
  );
});

test("bundleSidecarBinaries copies cua-driver.exe and optional sibling cua-driver-uia.exe into bin dir", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "honey-cua-bundle-"));
  t.after(() => rm(root, { recursive: true, force: true }));

  const sourceDir = join(root, "src-bin");
  const destDir = join(root, "resources", "bin");
  await mkdir(sourceDir, { recursive: true });
  await mkdir(destDir, { recursive: true });
  await writeFile(join(destDir, ".gitkeep"), "");
  await writeFile(join(destDir, "stale-binary.exe"), "stale");

  const driverSrc = join(sourceDir, "cua-driver.exe");
  const uiaSrc = join(sourceDir, "cua-driver-uia.exe");
  await writeFile(driverSrc, "driver-bytes");
  await writeFile(uiaSrc, "uia-bytes");

  const withUia = await bundleSidecarBinaries({
    destDir,
    env: { [HONEY_CUA_DRIVER_PATH_ENV]: driverSrc },
    platform: "win32",
  });

  assert.equal(withUia.source, "env_override");
  assert.equal(withUia.driverPath, join(destDir, "cua-driver.exe"));
  assert.equal(withUia.uiaHelperPath, join(destDir, "cua-driver-uia.exe"));
  assert.equal(existsSync(join(destDir, ".gitkeep")), true);
  assert.equal(existsSync(join(destDir, "stale-binary.exe")), false);
  assert.equal(await readFile(withUia.driverPath, "utf8"), "driver-bytes");
  assert.equal(await readFile(withUia.uiaHelperPath, "utf8"), "uia-bytes");

  await rm(uiaSrc, { force: true });
  const withoutUia = await bundleSidecarBinaries({
    destDir,
    env: { [HONEY_CUA_DRIVER_PATH_ENV]: driverSrc },
    platform: "win32",
  });

  assert.equal(withoutUia.uiaHelperPath, null);
  assert.equal(existsSync(join(destDir, "cua-driver-uia.exe")), false);
  assert.equal(await readFile(withoutUia.driverPath, "utf8"), "driver-bytes");
});
