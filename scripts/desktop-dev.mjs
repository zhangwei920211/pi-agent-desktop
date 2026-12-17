import { randomBytes } from "node:crypto";
import { spawn } from "node:child_process";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const STRIPPED_ENV_KEYS = [
  "PI_CODING_AGENT_DIR",
  "PI_CODING_AGENT_SESSION_DIR",
  "PI_PACKAGE_DIR",
  "NODE_OPTIONS",
];

/** Resolve Honey's unified AppData root (`%APPDATA%\Honey` on Windows, `~/.local/share/honey` on POSIX). */
export function resolveHoneyDataRoot(
  baseEnv = process.env,
  platform = process.platform,
  homeDir = os.homedir(),
) {
  const override = baseEnv.HONEY_APP_DATA_DIR?.trim();
  if (override) {
    return override;
  }
  if (platform === "win32") {
    const appData =
      baseEnv.APPDATA && baseEnv.APPDATA.trim().length > 0
        ? baseEnv.APPDATA
        : path.win32.join(homeDir, "AppData", "Roaming");
    return path.win32.join(appData, "Honey");
  }
  return path.posix.join(homeDir, ".local", "share", "honey");
}

/** Resolve Honey's isolated Pi agent directory for desktop dev mode. */
export function resolveHoneyDevAgentDir(
  baseEnv = process.env,
  platform = process.platform,
  homeDir = os.homedir(),
) {
  const pathImpl = platform === "win32" ? path.win32 : path.posix;
  return pathImpl.join(resolveHoneyDataRoot(baseEnv, platform, homeDir), "pi-agent");
}

/**
 * Strip inherited Pi/Node environment variables and inject Honey's unified
 * `HONEY_APP_DATA_DIR` and isolated `PI_CODING_AGENT_DIR` so dev runs match
 * packaged Rust storage roots and never touch the user's `~/.pi/agent`.
 * Keep in sync with `src-tauri/src/lib.rs` (`is_inside_legacy_pi_dir`) and
 * `desktop/server-launcher.cjs`.
 */
export function buildIsolatedDevEnv(
  baseEnv,
  desktopApiToken,
  { platform = process.platform, homeDir = os.homedir() } = {},
) {
  const env = { ...baseEnv };
  for (const key of STRIPPED_ENV_KEYS) {
    delete env[key];
  }
  const pathImpl = platform === "win32" ? path.win32 : path.posix;
  const dataRoot = resolveHoneyDataRoot(baseEnv, platform, homeDir);
  const agentDir = resolveHoneyDevAgentDir(baseEnv, platform, homeDir);
  const sessionDir = pathImpl.join(agentDir, "sessions");
  env.HONEY_APP_DATA_DIR = dataRoot;
  env.PI_CODING_AGENT_DIR = agentDir;
  env.PI_CODING_AGENT_SESSION_DIR = sessionDir;
  env.HONEY_REQUIRE_ISOLATED_AGENT_DIR = "1";
  env.PI_DESKTOP_API_TOKEN = desktopApiToken;
  return env;
}

function runDesktopDev() {
  const require = createRequire(import.meta.url);
  const tauriCli = require.resolve("@tauri-apps/cli/tauri.js");
  const desktopApiToken = randomBytes(32).toString("hex");
  const env = buildIsolatedDevEnv(process.env, desktopApiToken);
  mkdirSync(env.PI_CODING_AGENT_DIR, { recursive: true });
  mkdirSync(env.PI_CODING_AGENT_SESSION_DIR, { recursive: true });

  const child = spawn(process.execPath, [tauriCli, "dev", ...process.argv.slice(2)], {
    stdio: "inherit",
    env,
  });

  child.once("error", (error) => {
    console.error(error);
    process.exitCode = 1;
  });
  child.once("exit", (code, signal) => {
    if (signal) {
      process.kill(process.pid, signal);
      return;
    }
    process.exitCode = code ?? 1;
  });
}

if (
  process.argv[1] &&
  pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url
) {
  runDesktopDev();
}
