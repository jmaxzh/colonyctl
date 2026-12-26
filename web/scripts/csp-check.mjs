// Checks that the board, served by the real hub, triggers no Content-Security-Policy
// violation in a browser (docs/development.md §6). It runs the qarig binary (with the
// built board embedded) in a temporary data directory, with fake-codex as the node's Codex,
// dispatches jobs through the CLI, logs in with the one-time board link and goes through
// the board's views in the system's Google Chrome, driven by playwright-core. Nothing is
// downloaded and no real agent runs.
//
//   cd web && pnpm build && cd ..
//   cargo build --bin qarig --bin fake-codex     # embeds web/dist
//   cd web && pnpm csp-check
//
// It fails on any `securitypolicyviolation` event (listened for before the board's own
// scripts run) and on console errors that mention the Content Security Policy.
//
// Environment: CHROME_PATH runs another Chromium-based browser instead of Google Chrome
// (for example Microsoft Edge); QARIG_BIN names the qarig binary (default
// target/debug/qarig), with fake-codex next to it.
// Options: --headed (show the browser).
import { execFile, spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { chromium } from 'playwright-core';

const { values: options } = parseArgs({ options: { headed: { type: 'boolean', default: false } } });

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
const EXE = process.platform === 'win32' ? '.exe' : '';
const QARIG = resolve(process.env.QARIG_BIN || join(ROOT, 'target', 'debug', `qarig${EXE}`));
const FAKE_CODEX = join(dirname(QARIG), `fake-codex${EXE}`);
/** The task the first two jobs share, so the board shows a task with several jobs. */
const TASK = 'csp-check';
const CSP_TEXT = /content[- ]security[- ]policy/i;
/** An image of 1 by 1 pixel. */
const PNG =
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000d49444154789c63f8ffffff7f00' +
  '09fb03fd2a86e38a0000000049454e44ae426082';
const WIDE = { width: 1440, height: 900 };
const NARROW = { width: 400, height: 860 };

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** Polls `check` until it returns a truthy value; errors count as "not yet". */
async function until(what, check, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await check().catch(() => undefined);
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await sleep(200);
  }
}

/** A free port on 127.0.0.1, released again so that the hub can bind it. */
function freePort() {
  return new Promise((done, fail) => {
    const server = createServer();
    server.once('error', fail);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => done(port));
    });
  });
}

/** qarig's environment: the temporary directories, never the user's data or Codex. */
function environment(dirs) {
  const env = { ...process.env, QARIG_HOME: dirs.home, CODEX_HOME: dirs.codex };
  for (const name of ['CLAUDE_CODE_SESSION_ID', 'QARIG_JOB_ID', 'RUST_LOG']) delete env[name];
  return env;
}

/** Runs `qarig --json <args>` and returns what it printed, as JSON. */
function cli(env, args) {
  return new Promise((done, fail) => {
    execFile(QARIG, ['--json', ...args], { env, timeout: 90_000, windowsHide: true }, (error, stdout, stderr) => {
      if (error) {
        fail(new Error(`qarig ${args.join(' ')}: ${error.message}\n${stdout}${stderr}`));
        return;
      }
      try {
        done(JSON.parse(stdout));
      } catch {
        fail(new Error(`qarig ${args.join(' ')} printed no JSON: ${stdout}${stderr}`));
      }
    });
  });
}

/** Starts `qarig --json up`; `started` resolves to the JSON it prints once ready. */
function startUp(env) {
  const child = spawn(QARIG, ['--json', 'up'], { env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
  let stderr = '';
  child.stderr.setEncoding('utf8').on('data', (chunk) => {
    stderr = (stderr + chunk).slice(-8_000);
  });
  const started = new Promise((done, fail) => {
    let stdout = '';
    let printed = false;
    // Keep reading after the first value so that the pipe never fills up.
    child.stdout.setEncoding('utf8').on('data', (chunk) => {
      if (printed) return;
      stdout += chunk;
      try {
        const value = JSON.parse(stdout);
        printed = true;
        done(value);
      } catch {
        // Not complete yet: `up` prints one pretty-printed JSON value.
      }
    });
    child.once('error', fail);
    child.once('exit', (code, signal) => fail(new Error(`qarig up exited (${signal ?? code}):\n${stderr}`)));
    setTimeout(() => fail(new Error(`qarig up printed nothing within 60 s:\n${stderr}`)), 60_000).unref();
  });
  return { child, started, log: () => stderr };
}

/**
 * Stops `up`: SIGINT (as Ctrl+C) on Unix. Windows has no signal for one process, so it is
 * ended hard; by then no job runs, so nothing is lost.
 */
async function stopUp(child) {
  if (child.exitCode !== null || child.signalCode !== null) return;
  const exited = new Promise((done) => child.once('exit', done));
  child.kill(process.platform === 'win32' ? 'SIGKILL' : 'SIGINT');
  let timer;
  const timeout = new Promise((done) => {
    timer = setTimeout(() => done('timeout'), 30_000);
  });
  const first = await Promise.race([exited, timeout]);
  clearTimeout(timer);
  if (first === 'timeout') {
    child.kill('SIGKILL');
    await exited;
  }
}

/**
 * `init`, then free ports (so that a hub already running on this machine is left alone)
 * and fake-codex as the node's Codex executable.
 */
async function configure(dirs, env) {
  await cli(env, ['init', '--workspace-root', dirs.work]);
  const hubFile = join(dirs.home, 'qarig.toml');
  const ports = `api_port = ${await freePort()}\nnode_port = ${await freePort()}\n`;
  const hub = await readFile(hubFile, 'utf8');
  if (!/^\[hub\][ \t]*\r?\n/m.test(hub)) throw new Error(`no [hub] table in ${hubFile}`);
  await writeFile(hubFile, hub.replace(/^\[hub\][ \t]*\r?\n/m, (table) => table + ports));
  const nodeFile = join(dirs.home, 'node', 'node.toml');
  // A JSON string is a valid TOML basic string.
  const codex = `\n[runtimes.codex]\nexecutable = ${JSON.stringify(FAKE_CODEX)}\n`;
  await writeFile(nodeFile, (await readFile(nodeFile, 'utf8')) + codex);
}

/** Jobs for every row style and drawer: completed, crashed, running and queued. */
async function dispatchJobs(dirs, env) {
  const scenario = (name) => writeFile(join(dirs.codex, 'fake-codex.json'), JSON.stringify({ scenario: name }));
  const dispatch = async (prompt, task, more = []) => {
    const extra = [...(task === undefined ? [] : ['--task', task, '--task-title', 'CSP check']), ...more];
    const args = ['dispatch', '--agent', 'coder', '--prompt', prompt, '--workspace', dirs.repo, ...extra];
    return (await cli(env, args)).job;
  };
  const status = (job) => cli(env, ['status', String(job)]);
  const reach = async (job, state) => {
    let last = null;
    try {
      await until(`job #${job} to be ${state}`, async () => (last = await status(job)).state === state);
    } catch (error) {
      throw new Error(`${error.message}; last seen: ${JSON.stringify(last)}`);
    }
  };
  const finished = (job) => reach(job, 'finished');

  // Thinking, a command, a file change, usage and a final message.
  await scenario('success');
  const completed = await dispatch('Summarise the repository.', TASK);
  await finished(completed);
  // The agent exits in the middle of its turn.
  await scenario('crash');
  const crashed = await dispatch('Build it.', TASK);
  await finished(crashed);
  // Reports checks, one with an image as evidence.
  const report = (id, args) => ({ tool: 'report_checks', args: { results: [{ id, observation: `<b>${id}</b>`, ...args }] } });
  const evidence = [{ path: 'shot.png', description: 'The page' }, { path: 'client.log', description: 'The log' }];
  const turn = [
    { write: 'shot.png', hex: PNG },
    { write: 'client.log', text: 'a line' },
    report('A1', { status: 'passed' }),
    report('A2', { status: 'failed', baseline: 'passed', evidence }),
    { final: 'Done.' },
  ];
  await writeFile(join(dirs.codex, 'fake-codex.json'), JSON.stringify({ scenario: 'script', turns: [turn] }));
  const checked = await dispatch('Accept it.', TASK, ['--check', 'A1=It opens', '--check', 'A2=It closes']);
  await finished(checked);
  // Asks something and waits for the answer, until the check gives it.
  const asks = [{ tool: 'ask', args: { question: '<b>Which account?</b>', tried: 'none' } }, { final: 'Asked.' }];
  const goesOn = [report('Q1', { status: 'passed' }), { final: 'Done.' }];
  await writeFile(join(dirs.codex, 'fake-codex.json'), JSON.stringify({ scenario: 'script', turns: [asks, goesOn] }));
  const asking = await dispatch('Ask.', 'csp-check-question', ['--check', 'Q1=It has an account']);
  await until('the question', async () => (await status(asking)).question !== null);
  // The node runs one job at a time (`max_parallel = 1`), so the others wait for the answer.
  const running = await dispatch('Keep working.');
  const queued = await dispatch('Wait your turn.');
  /** Answers the question; then `running` reports a thinking step every 100 ms until stopped. */
  const answer = async () => {
    // Read by the next fake-codex; the one that asks has read its own.
    await scenario('until-released');
    await cli(env, ['answer', String(asking), 'The test account']);
    await finished(asking);
    await reach(running, 'running');
  };
  return { completed, crashed, checked, asking, running, queued, status, finished, answer };
}

const rowSelector = (job) => `tr[data-row-key="${job}"]:not(.semi-table-row-section)`;

/**
 * Logs in and goes through the board's views, collecting into `results` the CSP
 * violations (`view`, `kind`: event or console, `text`), other browser errors and the
 * views visited. The last view, `canary`, holds the check's own test violation.
 */
async function checkBoard(browser, loginUrl, jobs, results) {
  const base = new URL(loginUrl).origin;
  const { violations, notes, visited } = results;
  let view = 'start';

  const context = await browser.newContext({ viewport: WIDE, deviceScaleFactor: 1, colorScheme: 'light' });
  await context.exposeBinding('__cspViolation', (_source, event) => {
    const sample = event.sample ? `"${event.sample}"` : '';
    const text = [event.directive, 'blocked', event.blocked || 'inline', sample, event.source].filter(Boolean).join(' ');
    violations.push({ view, kind: 'event', text });
  });
  // Runs in every document before its own scripts; the binding is not subject to the CSP.
  await context.addInitScript(() => {
    document.addEventListener(
      'securitypolicyviolation',
      (event) => {
        window.__cspViolation({
          directive: event.effectiveDirective,
          blocked: event.blockedURI,
          sample: event.sample,
          source: event.sourceFile ? `at ${event.sourceFile}:${event.lineNumber}:${event.columnNumber}` : '',
        });
      },
      true,
    );
  });
  context.on('console', (message) => {
    if (message.type() !== 'error') return;
    const text = message.text();
    if (CSP_TEXT.test(text)) violations.push({ view, kind: 'console', text: `console: ${text}` });
    else notes.push(`${view}: console: ${text}`);
  });
  context.on('weberror', (error) => notes.push(`${view}: page error: ${error.error().message}`));

  const page = await context.newPage();
  page.setDefaultTimeout(20_000);
  const drawer = page.locator('.semi-sidesheet-inner');
  const visit = async (name, action) => {
    view = name;
    await action();
    // Let late effects (animations, tooltips, styles applied after a render) happen here.
    await page.waitForTimeout(400);
    visited.push(name);
    console.log(`visited: ${name}`);
  };
  const boardReady = async () => {
    if (await page.getByText('The board was not built into this qarig binary').count()) {
      throw new Error('the hub serves the placeholder page: run `pnpm build` in web/, then build qarig again');
    }
    await page.locator('[data-task-id]').first().waitFor();
  };
  const openDrawer = async () => {
    await drawer.waitFor();
    await drawer.locator('#log-heading').waitFor();
    await drawer.locator('.semi-timeline-item').first().waitFor();
  };
  const closeDrawer = async () => {
    await page.keyboard.press('Escape');
    await drawer.waitFor({ state: 'hidden' });
  };
  const clickAll = async (locator) => {
    for (const button of await locator.all()) if (await button.isVisible()) await button.click();
  };

  try {
    await visit('signed out', async () => {
      const response = await page.goto(`${base}/`);
      const policy = response?.headers()['content-security-policy'] ?? '';
      if (!policy.includes("default-src 'self'")) throw new Error(`the board is served without its CSP: "${policy}"`);
      await page.locator('.semi-banner').getByText(/^Not signed in\./).waitFor();
    });
    await visit('job table and nodes panel', async () => {
      await page.goto(loginUrl);
      await boardReady();
      for (const job of [jobs.completed, jobs.crashed, jobs.asking, jobs.running, jobs.queued]) {
        await page.locator(rowSelector(job)).waitFor();
      }
      await page.locator('#nodes-heading').waitFor();
    });
    await visit('job drawer: a question', async () => {
      await page.locator(rowSelector(jobs.asking)).getByText('Question', { exact: true }).waitFor();
      await page.locator(rowSelector(jobs.asking)).locator('a').first().click();
      await openDrawer();
      await drawer.getByText('<b>Which account?</b>', { exact: true }).waitFor();
      await drawer.getByText(`qarig answer ${jobs.asking} --question 1`).waitFor();
      await jobs.answer();
      // Without a reload: the board follows the job.
      await drawer.getByText('<b>Which account?</b>', { exact: true }).waitFor({ state: 'hidden' });
      await closeDrawer();
    });
    await visit('tooltips', async () => {
      await page.locator('button[aria-label$=" running"]').hover();
      await page.getByText(/^Running and reporting steps/).waitFor();
      await page.locator('section[aria-labelledby="nodes-heading"] li .semi-badge').first().hover();
      await page.getByText(/^Online · heartbeat/).waitFor();
    });
    await visit('top bar counts', async () => {
      await clickAll(page.locator('nav[aria-label="Job counts"] button[aria-disabled="false"]'));
    });
    await visit('job drawer: completed job, step log', async () => {
      await page.locator(rowSelector(jobs.completed)).locator('a').first().click();
      await openDrawer();
      await drawer.locator('#usage-heading').waitFor();
      await clickAll(drawer.getByRole('button', { name: 'more', exact: true }));
      await clickAll(drawer.getByRole('button', { name: /^Show all \d+ lines$/ }));
      await drawer.getByRole('button', { name: 'Jump to latest' }).click();
      await closeDrawer();
    });
    await visit('job drawer: checks and evidence', async () => {
      await page.locator(rowSelector(jobs.checked)).getByText('1/2 passed').waitFor();
      await page.locator(rowSelector(jobs.checked)).locator('a').first().click();
      await openDrawer();
      await drawer.getByText('<b>A2</b>').waitFor();
      const image = drawer.locator('[data-check="A2"] img');
      await until('the evidence to be shown', () => image.evaluate((img) => img.complete && img.naturalWidth === 1));
      await image.click();
      await page.locator('.semi-image-preview').waitFor();
      await page.keyboard.press('Escape');
      await page.locator('.semi-image-preview').waitFor({ state: 'hidden' });
      const log = await drawer.getByRole('link', { name: /client\.log/ }).getAttribute('href');
      const answer = await page.request.get(new URL(log, base).href);
      if (!answer.ok() || (await answer.text()) !== 'a line') throw new Error(`the log is not served: ${answer.status()}`);
      if (await drawer.isVisible()) await closeDrawer();
    });
    await visit('all rounds of a task', async () => {
      await page.locator(`[data-task-id="${TASK}"]`).getByRole('button', { name: 'All rounds' }).click();
      await drawer.getByRole('row', { name: /A2 It closes/ }).getByText('failed').waitFor();
      await closeDrawer();
    });
    await visit('job drawer: crashed job, deep link', async () => {
      await page.goto(`${base}/?job=${jobs.crashed}`);
      await boardReady();
      await openDrawer();
      await closeDrawer();
    });
    await visit('job drawer: running job, live steps', async () => {
      await page.locator(rowSelector(jobs.running)).locator('a').first().click();
      await openDrawer();
      const steps = () => drawer.locator('.semi-timeline-item').count();
      const before = await steps();
      await until('live steps in the drawer', async () => (await steps()) > before, 10_000);
      await closeDrawer();
    });
    await visit('dark mode', async () => {
      await page.getByRole('button', { name: 'Switch to dark mode' }).click();
      await page.locator('body[theme-mode="dark"]').waitFor({ state: 'attached' });
    });
    await visit('cancel a queued job', async () => {
      await page.locator(`button[aria-label="Cancel job #${jobs.queued}"]`).click();
      await page.getByRole('button', { name: 'Cancel job', exact: true }).click();
      await page.getByText(`Cancelled #${jobs.queued}`).waitFor();
    });
    await visit('stop a running job', async () => {
      await page.locator(`button[aria-label="Stop job #${jobs.running}"]`).click();
      await page.getByRole('button', { name: 'Stop job', exact: true }).click();
      await page.getByText(`Stopping #${jobs.running}`).waitFor();
      await jobs.finished(jobs.running);
    });
    await visit('earlier tasks', async () => {
      const show = page.getByRole('button', { name: 'Show earlier tasks' });
      await show.click();
      // Loaded, and nothing more to load.
      await show.waitFor({ state: 'hidden' });
    });
    await visit('task deep link', async () => {
      await page.goto(`${base}/?task=${TASK}`);
      await boardReady();
    });
    await visit('narrow layout and full-width drawer', async () => {
      await page.setViewportSize(NARROW);
      await page.goto(`${base}/?job=${jobs.completed}`);
      await boardReady();
      await openDrawer();
      await closeDrawer();
    });

    // Prove that the listener works: an inline style the check injects itself must be
    // reported. What is reported from here on is the check's own doing.
    await page.waitForTimeout(1_000);
    view = 'canary';
    await page.evaluate(() => {
      const style = document.createElement('style');
      style.textContent = '.csp-check-canary { color: red; }';
      document.head.append(style);
    });
    const reported = async () => violations.some((v) => v.view === 'canary' && v.kind === 'event');
    await until('the inline style injected by the check to be reported', reported, 10_000);
  } finally {
    await context.close();
  }
}

/** Prints what the check saw; true when the board triggered no CSP violation. */
function report({ violations, notes, visited }) {
  const found = violations.filter((v) => v.view !== 'canary');
  if (notes.length > 0) {
    console.log('\nOther browser errors (not CSP, not counted):');
    for (const note of new Set(notes)) console.log(`  ${note}`);
  }
  if (found.length > 0) {
    console.error(`\n${found.length} Content-Security-Policy violation(s):`);
    for (const { view, text } of found) console.error(`  [${view}] ${text}`);
    return false;
  }
  console.log(`\nNo Content-Security-Policy violation in ${visited.length} views.`);
  return true;
}

async function main() {
  for (const file of [QARIG, FAKE_CODEX]) {
    if (!existsSync(file)) throw new Error(`${file} is missing: run \`cargo build --bin qarig --bin fake-codex\``);
  }
  const root = await mkdtemp(join(tmpdir(), 'ccsp-'));
  const dirs = {
    home: join(root, 'home'),
    codex: join(root, 'codex'),
    work: join(root, 'work'),
    repo: join(root, 'work', 'repo'),
  };
  await mkdir(dirs.codex, { recursive: true });
  await mkdir(dirs.repo, { recursive: true });
  const env = environment(dirs);
  let up = null;
  let browser = null;
  try {
    const executablePath = process.env.CHROME_PATH || undefined;
    browser = await chromium
      .launch({ ...(executablePath ? { executablePath } : { channel: 'chrome' }), headless: !options.headed })
      .catch((error) => {
        throw new Error(`${error.message}\nInstall Google Chrome, or set CHROME_PATH to a Chromium-based browser.`);
      });
    console.log(`browser: ${executablePath ?? 'Google Chrome'} ${browser.version()}`);

    await configure(dirs, env);
    up = startUp(env);
    const started = await up.started;
    const loginUrl = started.boardLoginUrl;
    if (typeof loginUrl !== 'string' || !loginUrl.includes('/board/login?code=')) {
      throw new Error(`qarig up printed no login link: ${JSON.stringify(started)}`);
    }
    await until('the local node to come online', async () => {
      const nodes = await cli(env, ['status', '--nodes']);
      return nodes.some((n) => n.name === 'local' && n.online && n.acceptsNewWork);
    });
    const jobs = await dispatchJobs(dirs, env);

    const results = { violations: [], notes: [], visited: [] };
    try {
      await checkBoard(browser, loginUrl, jobs, results);
    } catch (error) {
      // Show what was seen before the failure, then fail.
      report(results);
      throw error;
    }
    const outcomes = [];
    for (const job of [jobs.completed, jobs.crashed, jobs.running, jobs.queued]) {
      outcomes.push(`#${job} ${(await jobs.status(job)).outcome}`);
    }
    console.log(`jobs: ${outcomes.join(', ')}`);
    if (!report(results)) process.exitCode = 1;
  } catch (error) {
    if (up !== null && up.log()) console.error(`qarig up wrote:\n${up.log()}`);
    throw error;
  } finally {
    await browser?.close();
    // End fake-codex's `until-released` turn in case the check failed before stopping it.
    await writeFile(join(dirs.codex, 'release'), '').catch(() => {});
    if (up !== null) await stopUp(up.child);
    await rm(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 500 });
  }
}

main().catch((error) => {
  console.error(`csp-check: ${error.stack ?? error}`);
  process.exitCode = 1;
});
