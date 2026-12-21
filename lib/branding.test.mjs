import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

async function loadBranding() {
  try {
    const { createJiti } = await import("jiti");
    const jiti = createJiti(import.meta.url);
    return await jiti.import("./branding.ts");
  } catch (error) {
    if (error && typeof error === "object" && "code" in error && error.code === "ERR_MODULE_NOT_FOUND") {
      return await import("./branding.ts");
    }
    throw error;
  }
}

const {
  APP_DISTRIBUTION_NAME,
  APP_REPOSITORY,
  APP_VERSION,
  APP_VERSION_DISPLAY,
  PRODUCT_NAME,
} = await loadBranding();

const userFacingFiles = [
  "app/layout.tsx",
  "components/AppShell.tsx",
  "components/ChatWindow.tsx",
  "components/SessionSidebar.tsx",
  "components/UpdateReminder.tsx",
];

test("locks the local user-facing product name", () => {
  assert.equal(PRODUCT_NAME, "Honey");
  assert.equal(APP_DISTRIBUTION_NAME, "honey-desktop");
  assert.equal(APP_REPOSITORY, "zhangwei920211/pi-agent-desktop");
  assert.match(APP_VERSION, /^\d+\.\d+\.\d+$/);
  assert.equal(
    APP_VERSION_DISPLAY,
    APP_VERSION.endsWith(".0") ? APP_VERSION.slice(0, -2) : APP_VERSION,
  );
  for (const relativePath of userFacingFiles) {
    const source = readFileSync(join(root, relativePath), "utf8");
    assert.doesNotMatch(source, /Pi Web/, `${relativePath} must use PRODUCT_NAME`);
  }

  const desktopSource = readFileSync(join(root, "src-tauri/src/lib.rs"), "utf8");
  const windowSource = readFileSync(join(root, "src-tauri/src/shell/window.rs"), "utf8");
  assert.doesNotMatch(desktopSource, /\.title\("(?!Honey)/);
  assert.match(windowSource, /\.title\("Honey"\)/);
});

test("aligns Tauri manifests to Honey and disables upstream updater", () => {
  const tauriConfRaw = readFileSync(join(root, "src-tauri/tauri.conf.json"), "utf8");
  const tauriConf = JSON.parse(tauriConfRaw);
  const windowsConf = JSON.parse(
    readFileSync(join(root, "src-tauri/tauri.windows.conf.json"), "utf8"),
  );

  assert.equal(tauriConf.productName, "Honey");
  assert.equal(tauriConf.identifier, "com.honey.desktop");
  assert.equal(tauriConf.bundle?.createUpdaterArtifacts, false);
  assert.ok(Array.isArray(tauriConf.plugins?.updater?.endpoints));
  assert.equal(tauriConf.plugins.updater.endpoints.length, 0);
  assert.doesNotMatch(tauriConfRaw, /abcwyc\/pi-agent-desktop/);

  assert.equal(windowsConf.productName, "Honey");
  assert.equal(windowsConf.identifier, "com.honey.desktop");
});

test("keeps build versions out of the interface", () => {
  const files = [
    "next.config.ts",
    "components/ChatWindow.tsx",
    "components/SessionSidebar.tsx",
  ];
  for (const relativePath of files) {
    const source = readFileSync(join(root, relativePath), "utf8");
    assert.doesNotMatch(source, /NEXT_PUBLIC_(?:APP|PI)_VERSION/, `${relativePath} exposes a version badge`);
  }
});
