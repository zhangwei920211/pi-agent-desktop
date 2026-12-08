import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  EXPECTED_NODE_MAJOR,
  EXPECTED_NODE_MODULE_VERSION,
  assertNodePtyAbiCompatible,
} from "./prepare-desktop.mjs";

const rootDir = dirname(dirname(fileURLToPath(import.meta.url)));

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
