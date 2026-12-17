// Parses the four authoritative surfaces of the Honey IPC contract and checks they agree.
// Surfaces: Rust #[tauri::command] signatures, lib.rs invoke_handler registration,
// permissions/desktop-shell.toml, capabilities/desktop-dialog.json, and the generated
// lib/honey-bindings.ts. Rust is the source of truth; the rest must mirror it.
import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export const rootDir = join(dirname(fileURLToPath(import.meta.url)), "..");

export const SOURCES = {
  rust: "src-tauri/src/honey/mod.rs",
  registration: "src-tauri/src/lib.rs",
  permissions: "src-tauri/permissions/desktop-shell.toml",
  capabilities: "src-tauri/capabilities/desktop-dialog.json",
  bindings: "lib/honey-bindings.ts",
};

const INJECTED_PARAM_TYPES = ["tauri::State", "tauri::AppHandle", "tauri::Window", "tauri::WebviewWindow"];

export function snakeToCamel(name) {
  return name.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
}

export function snakeToKebab(name) {
  return name.replaceAll("_", "-");
}

// Splits on commas that sit outside any <>, (), [] nesting.
function splitTopLevel(text) {
  const parts = [];
  let depth = 0;
  let current = "";
  for (const ch of text) {
    if (ch === "<" || ch === "(" || ch === "[") depth += 1;
    else if (ch === ">" || ch === ")" || ch === "]") depth -= 1;
    if (ch === "," && depth === 0) {
      parts.push(current.trim());
      current = "";
    } else {
      current += ch;
    }
  }
  if (current.trim()) parts.push(current.trim());
  return parts;
}

// Reads a balanced <...> group starting at the '<' at index i; returns [inner, endIndex].
function readAngleGroup(text, i) {
  let depth = 0;
  let inner = "";
  for (let j = i; j < text.length; j += 1) {
    const ch = text[j];
    if (ch === "<") {
      depth += 1;
      if (depth === 1) continue;
    } else if (ch === ">") {
      depth -= 1;
      if (depth === 0) return [inner.trim(), j];
    }
    inner += ch;
  }
  return [inner.trim(), text.length - 1];
}

function readParenGroup(text, i) {
  let depth = 0;
  let inner = "";
  for (let j = i; j < text.length; j += 1) {
    const ch = text[j];
    if (ch === "(") {
      depth += 1;
      if (depth === 1) continue;
    } else if (ch === ")") {
      depth -= 1;
      if (depth === 0) return [inner, j];
    }
    inner += ch;
  }
  return [inner, text.length - 1];
}

export function rustTypeToTs(type) {
  const t = type.trim();
  if (t === "()") return "null";
  if (t === "String" || t === "&str" || t === "str") return "string";
  if (t === "bool") return "boolean";
  if (/^(u8|u16|u32|u64|u128|usize|i8|i16|i32|i64|i128|isize|f32|f64)$/.test(t)) return "number";
  if (t.startsWith("Option<")) {
    const [inner] = readAngleGroup(t, t.indexOf("<"));
    return `${rustTypeToTs(inner)} | null`;
  }
  if (t.startsWith("Vec<")) {
    const [inner] = readAngleGroup(t, t.indexOf("<"));
    const mapped = rustTypeToTs(inner);
    return mapped.includes("|") ? `(${mapped})[]` : `${mapped}[]`;
  }
  if (t.startsWith("HashMap<") || t.startsWith("BTreeMap<")) {
    const [inner] = readAngleGroup(t, t.indexOf("<"));
    const [k, v] = splitTopLevel(inner);
    return `Record<${rustTypeToTs(k)}, ${rustTypeToTs(v)}>`;
  }
  return t;
}

export function parseRustCommands(text) {
  const commands = [];
  const attrRe = /#\[tauri::command\]/g;
  let m;
  while ((m = attrRe.exec(text)) !== null) {
    const after = text.slice(m.index + m[0].length);
    const fnMatch = after.match(/^\s*(?:#\[[^\]]*\]\s*)*pub\s+(async\s+)?fn\s+(honey_\w+)/);
    if (!fnMatch) continue;
    const isAsync = Boolean(fnMatch[1]);
    const name = fnMatch[2];
    let cursor = m.index + m[0].length + fnMatch[0].length;
    // Optional generic parameter list: <R: tauri::Runtime>
    const rest = text.slice(cursor);
    const genericMatch = rest.match(/^\s*</);
    if (genericMatch) {
      const open = cursor + rest.indexOf("<");
      const [, end] = readAngleGroup(text, open);
      cursor = end + 1;
    }
    const parenOpen = text.indexOf("(", cursor);
    if (parenOpen === -1) continue;
    const [paramText, parenClose] = readParenGroup(text, parenOpen);
    const tail = text.slice(parenClose + 1);
    const retMatch = tail.match(/^\s*->\s*/);
    let returnType = null;
    if (retMatch) {
      const retStart = parenClose + 1 + retMatch[0].length;
      const brace = text.indexOf("{", retStart);
      returnType = text.slice(retStart, brace === -1 ? undefined : brace).trim();
    }
    const params = [];
    for (const raw of splitTopLevel(paramText)) {
      if (!raw || !raw.includes(":")) continue;
      const colon = raw.indexOf(":");
      const pname = raw.slice(0, colon).trim().replace(/^mut\s+/, "");
      const ptype = raw.slice(colon + 1).trim();
      if (INJECTED_PARAM_TYPES.some((t) => ptype.startsWith(t))) continue;
      params.push({ name: pname, type: ptype, tsName: snakeToCamel(pname), tsType: rustTypeToTs(ptype) });
    }
    let inner = returnType;
    if (returnType && returnType.startsWith("HoneyResult<")) {
      [inner] = readAngleGroup(returnType, returnType.indexOf("<"));
    }
    // Doc comment immediately above the attribute block.
    const before = text.slice(0, m.index);
    const docLines = [];
    const lines = before.split("\n");
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      const line = lines[i].trim();
      if (line.startsWith("///")) docLines.unshift(line.slice(3).trim());
      else if (line === "" || line.startsWith("#[")) continue;
      else break;
    }
    commands.push({
      name,
      async: isAsync,
      params,
      returnType,
      tsReturnType: inner === null ? null : rustTypeToTs(inner),
      doc: docLines.join(" "),
      tsName: snakeToCamel(name),
      permission: `allow-${snakeToKebab(name)}`,
    });
  }
  return commands;
}

export function parseRegistration(text) {
  return [...text.matchAll(/honey::(honey_\w+)/g)].map((m) => m[1]);
}

export function parsePermissions(text) {
  const out = [];
  const blocks = text.split("[[permission]]").slice(1);
  for (const block of blocks) {
    const id = block.match(/identifier\s*=\s*"([^"]+)"/);
    const allow = block.match(/commands\.allow\s*=\s*\[([^\]]*)\]/);
    if (!id || !allow) continue;
    const cmds = allow[1].split(",").map((s) => s.trim().replace(/^"|"$/g, "")).filter(Boolean);
    out.push({ identifier: id[1], commands: cmds });
  }
  return out;
}

export function parseCapabilities(text) {
  const json = JSON.parse(text);
  const perms = (json.permissions ?? []).filter((p) => typeof p === "string");
  return { permissions: perms, windows: json.windows ?? [] };
}

export function parseTsBindings(text) {
  const commands = [];
  const re = /async\s+(honey\w+)\s*\(/g;
  let m;
  while ((m = re.exec(text)) !== null) {
    const name = m[1];
    const parenOpen = m.index + m[0].length - 1;
    const [paramText, parenClose] = readParenGroup(text, parenOpen);
    const tail = text.slice(parenClose + 1);
    const retMatch = tail.match(/^\s*:\s*Promise<Result<([\s\S]*?),\s*HoneyError>>\s*\{/);
    const bodyStart = parenClose + 1 + (retMatch ? retMatch[0].length : 0);
    const invokeMatch = text.slice(bodyStart, bodyStart + 600).match(/TAURI_INVOKE\(\s*"(\w+)"\s*(?:,\s*\{([^}]*)\})?\s*\)/);
    const params = splitTopLevel(paramText).filter((p) => p.includes(":")).map((p) => {
      const colon = p.indexOf(":");
      const rawName = p.slice(0, colon).trim();
      return {
        name: rawName.replace(/\?$/, ""),
        optional: rawName.endsWith("?"),
        type: p.slice(colon + 1).trim(),
      };
    });
    const payloadKeys = invokeMatch && invokeMatch[2] !== undefined
      ? splitTopLevel(invokeMatch[2]).map((k) => k.split(":")[0].trim()).filter(Boolean)
      : [];
    commands.push({
      name,
      params,
      tsReturnType: retMatch ? retMatch[1].trim() : null,
      invoke: invokeMatch ? invokeMatch[1] : null,
      payloadKeys,
      hasPayload: Boolean(invokeMatch && invokeMatch[2] !== undefined),
    });
  }
  return commands;
}

export function readSources(overrides = {}) {
  const out = {};
  for (const [key, rel] of Object.entries(SOURCES)) {
    out[key] = overrides[key] ?? readFileSync(join(rootDir, rel), "utf8");
  }
  return out;
}

export function findCallSites(text) {
  return [...text.matchAll(/commands\.(honey\w+)/g)].map((m) => m[1]);
}

const CALL_SITE_DIRS = ["components", "lib", "app", "hooks"];
const CALL_SITE_EXT = /\.(ts|tsx|mjs|js)$/;

export function readCallSites() {
  const found = new Map();
  const walk = (dir) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        if (entry.name === "node_modules" || entry.name.startsWith(".")) continue;
        walk(full);
      } else if (CALL_SITE_EXT.test(entry.name) && !entry.name.endsWith(".test.mjs")) {
        for (const name of findCallSites(readFileSync(full, "utf8"))) {
          if (!found.has(name)) found.set(name, []);
          found.get(name).push(full.slice(rootDir.length + 1).replaceAll("\\", "/"));
        }
      }
    }
  };
  for (const d of CALL_SITE_DIRS) {
    const abs = join(rootDir, d);
    if (existsSync(abs)) walk(abs);
  }
  return found;
}

// Phantom calls are hard defects; unconsumed commands are reported, not failed.
export function checkCallSites(callSites, commands) {
  const known = new Set(commands.map((c) => c.tsName));
  const phantom = [...callSites.keys()].filter((n) => !known.has(n));
  const unconsumed = commands.filter((c) => !callSites.has(c.tsName)).map((c) => c.name);
  return { phantom, unconsumed };
}

// Returns { commands, mismatches }. A mismatch is { command, surface, detail }.
export function checkAlignment(sources) {
  const rust = parseRustCommands(sources.rust);
  const registered = parseRegistration(sources.registration);
  const permissions = parsePermissions(sources.permissions);
  const capabilities = parseCapabilities(sources.capabilities);
  const ts = parseTsBindings(sources.bindings);
  const mismatches = [];
  const add = (command, surface, detail) => mismatches.push({ command, surface, detail });

  const rustNames = rust.map((c) => c.name);
  const tsByInvoke = new Map(ts.filter((c) => c.invoke).map((c) => [c.invoke, c]));
  const permByCmd = new Map();
  // desktop-shell.toml also grants non-Honey shell commands; this contract covers honey_* only.
  for (const p of permissions) for (const c of p.commands) if (c.startsWith("honey_")) permByCmd.set(c, p.identifier);

  const nameSets = {
    registration: new Set(registered),
    permissions: new Set(permByCmd.keys()),
    bindings: new Set(tsByInvoke.keys()),
    capabilities: new Set(capabilities.permissions),
  };
  for (const name of rustNames) {
    if (!nameSets.registration.has(name)) add(name, "registration", "command defined but not in invoke_handler");
    if (!nameSets.permissions.has(name)) add(name, "permissions", "no commands.allow entry in desktop-shell.toml");
    if (!nameSets.bindings.has(name)) add(name, "bindings", "no TAURI_INVOKE target in honey-bindings.ts");
    const expectedPerm = `allow-${snakeToKebab(name)}`;
    if (!nameSets.capabilities.has(expectedPerm)) add(name, "capabilities", `missing "${expectedPerm}" in desktop-dialog.json`);
    if (permByCmd.has(name) && permByCmd.get(name) !== expectedPerm) {
      add(name, "permissions", `identifier "${permByCmd.get(name)}" should be "${expectedPerm}"`);
    }
  }
  for (const [surface, set] of Object.entries(nameSets)) {
    if (surface === "capabilities") continue;
    for (const name of set) {
      if (!rustNames.includes(name)) add(name, surface, "present here but no Rust #[tauri::command] definition");
    }
  }
  const rustPermIds = new Set(rust.map((c) => c.permission));
  for (const p of capabilities.permissions) {
    if (p.startsWith("allow-honey-") && !rustPermIds.has(p)) add(p, "capabilities", "honey permission with no Rust command");
  }

  for (const cmd of rust) {
    const binding = tsByInvoke.get(cmd.name);
    if (!binding) continue;
    if (binding.name !== cmd.tsName) add(cmd.name, "bindings", `exported name "${binding.name}" should be "${cmd.tsName}"`);
    const expectedKeys = cmd.params.map((p) => p.tsName);
    if (JSON.stringify(binding.payloadKeys) !== JSON.stringify(expectedKeys)) {
      add(cmd.name, "bindings", `payload keys [${binding.payloadKeys}] should be [${expectedKeys}] (camelCase of Rust params)`);
    }
    if (binding.params.length !== cmd.params.length) {
      add(cmd.name, "bindings", `declares ${binding.params.length} params, Rust has ${cmd.params.length}`);
    }
    cmd.params.forEach((p, i) => {
      const tp = binding.params[i];
      if (!tp) return;
      if (tp.name !== p.tsName) add(cmd.name, "bindings", `param ${i} named "${tp.name}" should be "${p.tsName}"`);
      if (tp.type !== p.tsType) add(cmd.name, "bindings", `param "${p.name}" typed "${tp.type}" should be "${p.tsType}" (Rust ${p.type})`);
      const rustOptional = p.type.startsWith("Option<");
      if (rustOptional && !tp.type.includes("null")) add(cmd.name, "bindings", `Rust Option<...> param "${p.name}" must allow null in TS`);
    });
    if (cmd.tsReturnType !== null && binding.tsReturnType !== cmd.tsReturnType) {
      add(cmd.name, "bindings", `returns "${binding.tsReturnType}" should be "${cmd.tsReturnType}" (Rust ${cmd.returnType})`);
    }
  }

  const commands = rust.map((cmd) => {
    const binding = tsByInvoke.get(cmd.name);
    return {
      ...cmd,
      registered: nameSets.registration.has(cmd.name),
      permission: permByCmd.get(cmd.name) ?? cmd.permission,
      capabilityListed: nameSets.capabilities.has(`allow-${snakeToKebab(cmd.name)}`),
      binding: binding ?? null,
    };
  });
  return { commands, mismatches, counts: { rust: rust.length, registered: registered.length, permissions: permByCmd.size, capabilities: capabilities.permissions.filter((p) => p.startsWith("allow-honey-")).length, bindings: ts.length } };
}

export function renderDoc(result, consumption = null) {
  const { commands, counts } = result;
  const lines = [];
  lines.push("# Honey IPC 接口契约");
  lines.push("");
  lines.push("后端接口的权威来源是 `src-tauri/src/honey/mod.rs` 的 `#[tauri::command]` 签名。");
  lines.push("本文件由 `node scripts/honey-ipc.mjs doc` 生成，请勿手改；");
  lines.push("`node --test scripts/honey-ipc-alignment.test.mjs` 会校验本文与源码一致。");
  lines.push("");
  lines.push("## 五方对齐");
  lines.push("");
  lines.push("| 面 | 位置 | 数量 |");
  lines.push("| --- | --- | --- |");
  lines.push(`| Rust 命令定义 | \`src-tauri/src/honey/mod.rs\` | ${counts.rust} |`);
  lines.push(`| invoke_handler 注册 | \`src-tauri/src/lib.rs\` | ${counts.registered} |`);
  lines.push(`| 权限 commands.allow | \`src-tauri/permissions/desktop-shell.toml\` | ${counts.permissions} |`);
  lines.push(`| capability 授权 | \`src-tauri/capabilities/desktop-dialog.json\` | ${counts.capabilities} |`);
  lines.push(`| TS 绑定 | \`lib/honey-bindings.ts\`（tauri-specta 生成） | ${counts.bindings} |`);
  lines.push("");
  lines.push("## 命名与类型约定");
  lines.push("");
  lines.push("- Rust `honey_snake_case` → TS `honeySnakeCase`；权限标识 `allow-honey-kebab-case`。");
  lines.push("- Tauri 把 JS 侧 camelCase 实参映射到 Rust snake_case 形参，所以 TS 载荷键是 camelCase。");
  lines.push("- `tauri::State` / `tauri::AppHandle` 是注入参数，不出现在 TS 签名里。");
  lines.push("- 返回一律 `HoneyResult<T>` → `Promise<Result<T, HoneyError>>`；`()` → `null`，`Option<T>` → `T | null`，`Vec<T>` → `T[]`。");
  lines.push("- 调用方必须判 `status === \"ok\"`；`error` 分支是 `HoneyError`，不要吞掉。");
  lines.push("");
  lines.push("## 命令清单");
  lines.push("");
  lines.push("| 命令 | async | 参数（Rust → TS） | 返回 | 权限 |");
  lines.push("| --- | --- | --- | --- | --- |");
  for (const c of commands) {
    const params = c.params.length === 0 ? "—" : c.params.map((p) => `\`${p.name}: ${p.type}\` → \`${p.tsName}: ${p.tsType}\``).join("<br>");
    const ret = `\`${c.returnType}\` → \`${c.tsReturnType}\``;
    lines.push(`| \`${c.name}\` | ${c.async ? "是" : "否"} | ${params} | ${ret} | \`${c.permission}\` |`);
  }
  if (consumption) {
    const { callSites, phantom, unconsumed } = consumption;
    lines.push("");
    lines.push("## 前端消费");
    lines.push("");
    lines.push(`前端调用点覆盖 ${callSites.size} / ${commands.length} 个命令。`);
    lines.push("");
    if (phantom.length > 0) {
      lines.push(`**幽灵调用（调用了不存在的命令）**：${phantom.map((p) => `\`${p}\``).join("、")}`);
      lines.push("");
    }
    if (unconsumed.length > 0) {
      lines.push(`已定义但无前端调用方（${unconsumed.length} 个，后端可用、UI 未接）：`);
      lines.push("");
      for (const name of unconsumed) lines.push(`- \`${name}\``);
      lines.push("");
    }
    lines.push("| 命令 | 调用位置 |");
    lines.push("| --- | --- |");
    for (const c of commands) {
      const sites = callSites.get(c.tsName);
      if (!sites) continue;
      lines.push(`| \`${c.tsName}\` | ${[...new Set(sites)].map((s) => `\`${s}\``).join("<br>")} |`);
    }
  }
  lines.push("");
  lines.push("## 命令说明");
  lines.push("");
  for (const c of commands) {
    lines.push(`### \`${c.name}\``);
    lines.push("");
    lines.push(c.doc || "（源码无文档注释）");
    lines.push("");
    lines.push(`- TS：\`commands.${c.tsName}(${c.params.map((p) => `${p.tsName}: ${p.tsType}`).join(", ")})\``);
    lines.push(`- 注册：${c.registered ? "已注册" : "**未注册**"}；capability：${c.capabilityListed ? "已授权" : "**未授权**"}`);
    lines.push("");
  }
  return lines.join("\n");
}

function main() {
  const mode = process.argv[2] ?? "check";
  const sources = readSources();
  const result = checkAlignment(sources);
  const callSites = readCallSites();
  const { phantom, unconsumed } = checkCallSites(callSites, result.commands);
  const consumption = { callSites, phantom, unconsumed };
  if (mode === "doc") {
    const target = join(rootDir, "docs/agents/honey-ipc.md");
    writeFileSync(target, renderDoc(result, consumption), "utf8");
    console.log(`wrote ${target} (${result.commands.length} commands, ${callSites.size} consumed)`);
    return;
  }
  console.log("counts:", JSON.stringify(result.counts));
  console.log(`call sites: ${callSites.size} consumed, ${unconsumed.length} unconsumed, ${phantom.length} phantom`);
  if (phantom.length > 0) {
    for (const p of phantom) console.log(`  [call-site] ${p}: called but no such command`);
  }
  if (result.mismatches.length === 0 && phantom.length === 0) {
    console.log(`ALIGNMENT OK — ${result.commands.length} commands agree across all five surfaces`);
    return;
  }
  console.log(`MISMATCHES (${result.mismatches.length}):`);
  for (const m of result.mismatches) console.log(`  [${m.surface}] ${m.command}: ${m.detail}`);
  process.exitCode = 1;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) main();
