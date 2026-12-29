// The headless browser the browser tests run in. Chrome by default;
// FACETFUL_BROWSER names another Chrome or a Firefox, or one of
// Playwright's browsers as playwright:webkit (needs the playwright package,
// which CI installs: WebKit has no plain command to run). The page reports its own result to
// the test's server, so no browser needs a remote-control protocol.
import { execSync, spawn } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { once } from "node:events";
import { tmpdir } from "node:os";
import { join } from "node:path";

function engineOf(binary) {
  // --version, not `command -v`: on GitHub's Ubuntu image `chromium-browser`
  // is a snap stub that exits without ever starting; the browser there is
  // google-chrome
  try {
    const version = execSync(`"${binary}" --version`, { stdio: ["ignore", "pipe", "ignore"], timeout: 15000 }).toString();
    return /Chrom/.test(version) ? "Chromium" : /Firefox/.test(version) ? "Firefox" : null;
  } catch { return null; }
}

function findBrowser() {
  const named = process.env.FACETFUL_BROWSER;
  const candidates = named ? [named] : [process.env.CHROME_BIN, "google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "chrome"].filter(Boolean);
  for (const binary of candidates) {
    const engine = engineOf(binary);
    if (engine) return { binary, engine };
  }
  console.error(`no browser found among ${candidates.join(", ")} (set FACETFUL_BROWSER)`);
  process.exit(1);
}

const argsFor = {
  Chromium: (profile, url) => [
    "--headless=new", "--no-proxy-server", `--user-data-dir=${profile}`,
    "--no-first-run", "--no-default-browser-check", "--disable-gpu", "--disable-crash-reporter", `--crash-dumps-dir=${profile}`,
    // CI runners: no user namespaces for Chrome's sandbox, and a tiny /dev/shm
    ...(process.env.CI || process.env.FACETFUL_NO_CHROME_SANDBOX ? ["--no-sandbox", "--disable-dev-shm-usage"] : []),
    url,
  ],
  Firefox: (profile, url) => {
    writeFileSync(join(profile, "user.js"), `user_pref("network.proxy.type", 0);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("app.update.enabled", false);
`);
    return ["--headless", "--no-remote", "--profile", profile, url];
  },
};

// A profile on disk, not Playwright's default private one: a private window
// may have no OPFS.
async function openPlaywright(name, url) {
  const playwright = await import("playwright");
  const profile = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), "facetful-browser-"));
  const engine = `Playwright ${name}`;
  const lines = [];
  const context = await playwright[name].launchPersistentContext(profile);
  const page = await context.newPage();
  page.on("console", (m) => lines.push(`[${m.type()}] ${m.text()}`));
  page.on("pageerror", (e) => lines.push(`[error] ${e.stack ?? e}`));
  const exited = new Promise((_, reject) => {
    page.on("crash", () => reject(new Error(`${engine}: the page crashed\n${lines.join("\n")}`)));
    context.on("close", () => reject(new Error(`${engine} closed\n${lines.join("\n")}`)));
  });
  exited.catch(() => {});
  await page.goto(url);
  return {
    engine, exited,
    stderr: () => lines.slice(-20).join("\n"),
    async close() { await context.close(); rmSync(profile, { recursive: true, force: true, maxRetries: 5 }); },
  };
}

/** Opens `url` in a fresh profile. `exited` rejects if the browser stops by itself. */
export async function openBrowser(url) {
  const named = process.env.FACETFUL_BROWSER?.match(/^playwright:(\w+)$/);
  if (named) return openPlaywright(named[1], url);
  const { binary, engine } = findBrowser();
  const profile = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), "facetful-browser-"));
  // what the browser writes under HOME stays inside the profile; its own
  // process group, so that its helper processes go with it
  const child = spawn(binary, argsFor[engine](profile, url), {
    stdio: ["ignore", "ignore", "pipe"], detached: true,
    env: { ...process.env, HOME: profile, XDG_CONFIG_HOME: profile, XDG_CACHE_HOME: profile, XDG_DATA_HOME: profile },
  });
  let stderr = "";
  child.stderr.on("data", (d) => { stderr = (stderr + d).slice(-4000); });
  const kill = () => { try { process.kill(-child.pid, "SIGKILL"); } catch {} };
  const remove = () => { try { rmSync(profile, { recursive: true, force: true, maxRetries: 5 }); } catch {} };
  const atExit = () => { kill(); remove(); };
  process.on("exit", atExit);
  const exited = new Promise((_, reject) => {
    child.on("error", reject);
    child.on("exit", (code, signal) => reject(new Error(`${engine} exited (${code ?? signal})\n${stderr}`)));
  });
  exited.catch(() => {});
  return {
    engine, exited,
    stderr: () => stderr,
    async close() {
      if (child.pid && child.exitCode === null && child.signalCode === null) { const gone = once(child, "exit"); kill(); await gone; }
      process.off("exit", atExit);
      remove();
    },
  };
}
