import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const source = await readFile(new URL("./AppShell.tsx", import.meta.url), "utf8");

test("first paint does not read tab sessionStorage or desktop localStorage", () => {
  assert.match(
    source,
    /const \[persistedWorkspace, setPersistedWorkspace\] = useState<PersistedWorkspace \| null>\(null\);/,
  );
  assert.match(
    source,
    /const \[initialNavigation, setInitialNavigation\] = useState\(\(\) => getInitialNavigation\(searchParams\)\);/,
  );
  assert.doesNotMatch(
    source,
    /useState\(\(\) => getInitialNavigation\(searchParams,\s*getTabOpen/,
  );
});

test("desktop Honey default waits for hydration and preserves explicit views and sessions", () => {
  assert.match(source, /const \[desktopMode, setDesktopMode\] = useState\(false\);/);
  assert.match(source, /useLayoutEffect\(\(\) => \{\s*if \(isTauriDesktop\(\)\) setDesktopMode\(true\);\s*\}, \[\]\);/);
  assert.match(source, /useState<WorkspaceView>\(\(\) =>\s*parseWorkspaceView\(searchParams\?\.get\("view"\)\),/);
  assert.match(source, /if \(!desktopWorkspaceRestoredRef\.current && desktopMode\) \{[\s\S]*?if \(!searchParams\?\.get\("session"\) && !searchParams\?\.get\("cwd"\)\) \{\s*setWorkspaceView\(\(view\) => view \?\? "honey"\)/);
});

test("sidebar picks leave Honey even when reselecting the session behind it", () => {
  const pick = source.slice(source.indexOf("const handleSelectSession ="), source.indexOf("const handleNewSession ="));
  assert.match(pick, /if \(!isRestore\) setWorkspaceView\(null\);[\s\S]*?selectedSession\.id === session\.id && sameProject[\s\S]*?if \(pageOpenRef\.current\) \{\s*router\.replace\(`\?session=/);
  assert.match(source, /const handleNewSession = [\s\S]*?if \(honeyReplayNavigationLockedRef\.current\) return;[\s\S]*?setWorkspaceView\(null\)/);
});

test("applies desktop workspace and tab session memory after mount instead of suppressing hydration", () => {
  assert.match(
    source,
    /useLayoutEffect\(\(\) => \{[\s\S]*?resolveInitialNavigation\(searchParams, workspace\)[\s\S]*?const next = withTabOpen\(base, getTabOpen\(\)\);[\s\S]*?setInitialNavigation\(next\);[\s\S]*?if \(next\.sessionId\) setInitialSessionRestored\(false\);[\s\S]*?\}, \[desktopMode, initialNavigation, searchParams\]\);/,
  );
  assert.doesNotMatch(source, /suppressHydrationWarning/);
});

test("writes the session URL when tab memory restores onto an empty address bar", () => {
  assert.match(
    source,
    /if \(!isRestore \|\| new URLSearchParams\(window\.location\.search\)\.get\("session"\) !== session\.id\) \{\s+router\.replace\(`\?session=\$\{encodeURIComponent\(session\.id\)\}`/,
  );
});

test("New session is remembered as this tab's selection", () => {
  const start = source.indexOf("  const handleNewSession = useCallback");
  const end = source.indexOf("  // Global keyboard shortcuts", start);
  const body = source.slice(start, end);
  assert.match(body, /router\.replace\(`\?cwd=\$\{encodeURIComponent\(cwd\)\}`/);
});

test("deleting the current session forgets its tab memory", () => {
  const start = source.indexOf("  const handleSessionDeleted = useCallback");
  const end = source.indexOf("  const handleOpenFile = useCallback", start);
  const body = source.slice(start, end);
  assert.match(body, /clearTabOpenSession\(sessionId\);/);
  assert.ok(body.indexOf("clearTabOpenSession(sessionId)") < body.indexOf("setSelectedSession(null)"));
});

test("heavy non-initial AppShell panels are code-split and Honey landing reports desktop ready", () => {
  for (const name of ["ChatWindow", "SettingsPanel", "ProjectTrustDialog", "ArtifactsView"]) {
    assert.match(
      source,
      new RegExp(`const ${name} = lazyClient\\(\\(\\) => import\\("[^"]+"\\)\\.then\\(\\(m\\) => m\\.${name}\\)\\);`),
      `${name} should be lazily imported on the client`,
    );
    assert.doesNotMatch(
      source,
      new RegExp(`^import \\{[^}]*\\b${name}\\b[^}]*\\} from`, "m"),
      `${name} should not have a static value import`,
    );
  }
  assert.match(source, /useReportDesktopReady\(honeyOpen,\s*"honey"\);/);
});
