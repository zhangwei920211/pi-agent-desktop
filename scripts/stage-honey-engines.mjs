import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { mkdir, readFile, writeFile, mkdtemp, rm } from "node:fs/promises";
import { existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { tmpdir } from "node:os";

const here = dirname(fileURLToPath(import.meta.url));
const artifacts = [
  ["cua", "https://github.com/trycua/cua/releases/download/cua-driver-rs-v0.73.3/cua-driver-rs-0.73.3-windows-x86_64.zip", "c0ee69bde9d6c28b269b75863539708b2fed0dcefd8e3ce88e35bf06aae9c183"],
  ["agent-desktop", "https://github.com/vercel-labs/agent-desktop/releases/download/v1.4.1/agent-desktop-v1.4.1-x86_64-pc-windows-msvc.tar.gz", "6eedf935ad62b73bd8fe2ce029d870694455f9a0b26bc5a548d4e0eebf8a0f7d"],
  ["windows-mcp", "https://www.python.org/ftp/python/3.14.6/python-3.14.6-embed-amd64.zip", "df901e84a896ff1ee720ad03377e0c8d8c2244fda79808aeeaff6316df1cb75c"],
];

export async function stageHoneyEngines(bin, cache = process.env.HONEY_ENGINE_ARCHIVE_DIR) {
  if (process.platform !== "win32") return;
  if (process.arch !== "x64") throw Error("Honey engines require Windows x64");
  const temp = await mkdtemp(join(tmpdir(), "honey-stage-"));
  try {
    for (const [name, url, digest] of artifacts) {
      const dir = name === "cua" ? bin : join(bin, name);
      const archive = cache ? join(cache, name === "agent-desktop" ? "ad.tar.gz" : name === "cua" ? "cua.zip" : "python.zip") : join(temp, name);
      if (!cache) execFileSync("curl.exe", ["-fsSL", "--retry", "2", "-o", archive, url]);
      if (createHash("sha256").update(await readFile(archive)).digest("hex") !== digest) throw Error("Digest mismatch " + name);
      await mkdir(dir, { recursive: true });
      if (name === "cua") {
        const prefix = "cua-driver-rs-0.73.3-windows-x86_64/";
        execFileSync("tar.exe", ["-xf", archive, "-C", dir, "--strip-components", "1",
          ...["cua-driver.exe", "cua-driver-uia.exe", "LICENSE", "THIRD_PARTY_NOTICES.md"].map(file => prefix + file)]);
        continue;
      }
      execFileSync("tar.exe", ["-xf", archive, "-C", dir]);
      if (name === "windows-mcp") {
        await writeFile(join(dir, "python314._pth"), "python314.zip\n.\nLib/site-packages\nimport site\n");
        execFileSync("uv", ["pip", "install", "--no-config", "--python-version", "3.14", "--target", join(dir, "Lib/site-packages"),
          "--only-binary", ":all:", "--require-hashes", "-r", join(here, "windows-mcp-requirements.txt")], { stdio: "inherit" });
      } else {
        const cached = cache && join(cache, "agent-desktop.LICENSE");
        const license = cached && existsSync(cached) ? cached : join(temp, "agent-desktop.LICENSE");
        if (license !== cached) {
          execFileSync("curl.exe", ["-fsSL", "--retry", "2", "-o", license, "https://raw.githubusercontent.com/vercel-labs/agent-desktop/v1.4.1/LICENSE"]);
        }
        const data = await readFile(license);
        if (createHash("sha256").update(data).digest("hex") !== "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30") {
          throw Error("Digest mismatch agent-desktop LICENSE");
        }
        await writeFile(join(dir, "LICENSE"), data);
      }
    }
    await writeFile(join(bin, "engines.json"), JSON.stringify({cua:"0.73.3",agentDesktop:"1.4.1", windowsMcp:"0.9.1", python:"3.14.6", artifacts}, null, 2));
  } finally {
    await rm(temp, { recursive: true, force: true });
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  await stageHoneyEngines(join(here, "../src-tauri/resources/bin"), process.argv[2]);
}
