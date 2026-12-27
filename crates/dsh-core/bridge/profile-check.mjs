import { spawnSync } from "node:child_process";
import { constants } from "node:fs";
import { open } from "node:fs/promises";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";

const [cli, profile, check] = process.argv.slice(1);
const resolveFromHarness = createRequire(cli).resolve;

async function harnessModule(name) {
  let filename;
  try {
    filename = resolveFromHarness(name);
  } catch (error) {
    if (error.code === "MODULE_NOT_FOUND") return undefined;
    throw error;
  }
  return import(pathToFileURL(filename).href);
}

async function composedEntries() {
  const include = await harnessModule("@deepseek-ai/cordis-plugin-include");
  const dump = spawnSync(process.execPath, [cli, "--profile", profile, "--dump-config"], {
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    timeout: 20_000,
    windowsHide: true,
  });
  if (dump.status !== 0) throw new Error("Harness could not compose the profile");
  if (!include?.parseEntryYaml) return undefined;
  const entries = include.parseEntryYaml(dump.stdout);
  if (!Array.isArray(entries)) throw new Error("Expected a Cordis entry list");
  return entries;
}

function* inlineEntries(entries) {
  for (const entry of entries) {
    yield entry;
    if (Array.isArray(entry?.config) && (entry.group === true || entry.name === "cordis:group")) {
      yield* inlineEntries(entry.config);
    }
  }
}

async function checkProfile() {
  const entries = await composedEntries();
  const loader = await harnessModule("@deepseek-ai/cordis-plugin-loader");
  if (!entries || !loader?.validateOptions) return;
  for (const entry of inlineEntries(entries)) {
    if (loader.validateOptions(entry, loader.EntryTree.sep).length !== 0) {
      throw new Error("Invalid Cordis entry options");
    }
  }
}

async function credentialIssue() {
  const provider = await harnessModule("@deepseek-ai/dsh-credentials-local");
  if (!provider?.renderFlatLayoutMigration || !provider?.resolveSpec) return;
  const entries = await composedEntries();
  if (!entries) throw new Error("Could not read the managed credentials configuration");
  for (const entry of inlineEntries(entries)) {
    if (entry?.name !== "@deepseek-ai/dsh-credentials-local" || entry.disabled === true) continue;
    const config = entry.config ?? {};
    if ([config.path, config.dshHome].some((value) => value != null && typeof value !== "string")) {
      return { code: "credentialsPathUnresolved" };
    }
    const { filename } = provider.resolveSpec(config);
    let handle;
    try {
      const nonblocking = process.platform === "win32" ? 0 : constants.O_NONBLOCK;
      handle = await open(filename, constants.O_RDONLY | nonblocking);
      const info = await handle.stat();
      if (!info.isFile()) throw new Error("Expected a regular credentials file");
      if (process.platform !== "win32" && (info.mode & 0o077) !== 0) {
        return { code: "credentialsPermissions", mode: (info.mode & 0o777).toString(8).padStart(4, "0") };
      }
      if (provider.renderFlatLayoutMigration(await handle.readFile("utf8")) !== undefined) {
        return { code: "credentialsLegacyFormat" };
      }
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    } finally {
      await handle?.close();
    }
  }
}

try {
  if (check === "credentials") {
    const issue = await credentialIssue();
    if (issue) {
      process.stdout.write(JSON.stringify(issue));
      process.exitCode = 1;
    }
  } else {
    await checkProfile();
  }
} catch {
  // Config and credential parsing errors can contain raw settings or secrets.
  process.exitCode = 1;
}
