// The headless Chrome the browser tests run in: which binary, and its flags.
import { execSync } from "node:child_process";

// the first candidate that really is a Chrome: `command -v` is not enough
// (on GitHub's Ubuntu image `chromium-browser` is a snap stub that exits
// without ever opening a port; the browser there is google-chrome)
export function findBrowser() {
  const candidates = [process.env.FACETFUL_BROWSER, process.env.CHROME_BIN, "google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "chrome"].filter(Boolean);
  const isChrome = (b) => { try { return /Chrom/.test(execSync(`${b} --version`, { stdio: ["ignore", "pipe", "ignore"], timeout: 15000 }).toString()); } catch { return false; } };
  const browser = candidates.find(isChrome);
  if (!browser) { console.error(`no Chromium/Chrome found among ${candidates.join(", ")} (set FACETFUL_BROWSER)`); process.exit(1); }
  return browser;
}

export const browserArgs = (profile) => [
  "--headless=new", "--no-proxy-server", `--user-data-dir=${profile}`,
  "--no-first-run", "--no-default-browser-check", "--disable-gpu", "--disable-crash-reporter", `--crash-dumps-dir=${profile}`,
  // CI runners: no user namespaces for Chrome's sandbox, and a tiny /dev/shm
  ...(process.env.CI || process.env.FACETFUL_NO_CHROME_SANDBOX ? ["--no-sandbox", "--disable-dev-shm-usage"] : []),
];

/** Keeps what Chrome writes under HOME inside the profile. */
export const browserEnv = (profile) => ({ ...process.env, HOME: profile, XDG_CONFIG_HOME: profile, XDG_CACHE_HOME: profile });
