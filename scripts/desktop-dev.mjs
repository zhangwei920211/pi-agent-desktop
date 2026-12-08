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

/** Resolve Honey's isolated Pi agent directory for desktop dev mode. */
export function resolveHoneyDevAgentDir(
  baseEnv = process.env,
  platform = process.platform,
  homeDir = os.homedir(),
) {
  if (platform === "win32") {
    const appData =
      baseEnv.APPDATA && baseEnv.APPDATA.trim().length > 0
        ? baseEnv.APPDATA
        : path.win32.join(homeDir, "AppData", "Roaming");
    return path.win32.join(appData, "Honey", "pi-agent");
  }
  return path.posix.join(homeDir, ".local", "share", "honey", "pi-agent");
}

/**
 * Strip inherited Pi/Node environment variables and inject Honey's isolated
 * `PI_CODING_AGENT_DIR` so dev runs never touch the user's `~/.pi/agent`.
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
  const agentDir = resolveHoneyDevAgentDir(baseEnv, platform, homeDir);
  const sessionDir = pathImpl.join(agentDir, "sessions");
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
