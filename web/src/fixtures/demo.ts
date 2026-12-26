/**
 * Demo data for mock mode (`pnpm dev`, the screenshot script). Everything here is
 * fictional: the app ("shop"), repositories, devices and sessions are made up.
 *
 * Jobs are written in a compact form and turned into the API's generated types
 * (`JobView`, `StepView`, `TaskView`, `NodeView`) by the builders below, the way the hub
 * would describe them. The board clock starts at `DEMO_NOW` and then advances in real
 * time, so running jobs keep ticking while the page is open.
 */
import type {
  FileChangeKind,
  JobState,
  JobView,
  NodeView,
  Outcome,
  StepPayload,
  StepView,
  TaskCounts,
  TaskView,
  TokenCounts,
  Verdict,
  WaitingFor,
} from '../api/types';
import type { StopInfo } from '../generated/StopInfo';
import { firstLine } from '../lib/format';
import { demoCommit, demoContinues, demoCounts, demoFiles, demoLocal, demoQuestion } from './report';

/**
 * `at('15:15:02')` → ISO timestamp for that wall-clock time on the demo day, in the
 * viewer's timezone, so the mock reads the same everywhere. Hours past 23 roll over to
 * the next day; `daysAgo` moves the day back.
 */
function at(hms: string, daysAgo = 0): string {
  const [h = 0, m = 0, s = 0] = hms.split(':').map(Number);
  return new Date(2026, 11, 21 - daysAgo, h, m, s).toISOString();
}

export const DEMO_NOW = at('15:42:30');

/** The hub's `[hub] quiet_after_s` in the demo. */
export const DEMO_QUIET_AFTER_S = 600;

type Runtime = JobView['runtime'];

interface AgentRef {
  name: string;
  runtime: Runtime;
  model: string | null;
}

const androidTester: AgentRef = { name: 'android-tester', runtime: 'codex', model: 'gpt-6.2-sol' };
const webReviewer: AgentRef = { name: 'web-reviewer', runtime: 'claude-code', model: 'opus' };
const geminiDocs: AgentRef = { name: 'gemini-docs', runtime: 'acp:gemini', model: null };

/** Token counts from total input, the cached part of it, output and reasoning. */
const tokens = (input: number, cached: number, output: number, reasoning: number): TokenCounts => ({
  inputUncached: input - cached,
  cacheRead: cached,
  cacheWrite: 0,
  output,
  reasoning,
});

/** Steps as written here; `command` becomes a `tool_call` plus its `tool_result`. */
type AuthoredStep = { at: string } & (
  | { kind: 'lifecycle'; text: string }
  | { kind: 'thinking'; text: string }
  | { kind: 'message'; markdown: string }
  | { kind: 'command'; command: string; exitCode: number | null; durationMs: number | null; output: string }
  | { kind: 'fileChange'; path: string; change: FileChangeKind; additions: number; deletions: number }
  | { kind: 'usage'; tokens: TokenCounts }
  | { kind: 'error'; text: string }
);

interface AuthoredJob {
  id: number;
  task: string;
  title: string;
  agent: AgentRef;
  node: string | null;
  state: JobState;
  outcome?: Outcome;
  nodeOutcome?: Outcome;
  verdict: Verdict | null;
  queuedAt: string;
  startedAt: string | null;
  finishedAt: string | null;
  lastActivityAt: string;
  quietSince?: string;
  tokens: TokenCounts | null;
  waitingFor?: WaitingFor;
  stop?: StopInfo;
  /** The agent's final report (Markdown); becomes the last message step. */
  conclusion?: string;
  /** For `agent_error` and `infra_error` ends. */
  error?: string;
  steps: AuthoredStep[];
}

function payloads(step: AuthoredStep, callId: string): StepPayload[] {
  switch (step.kind) {
    case 'lifecycle':
      return [{ kind: 'lifecycle', event: 'note', text: step.text }];
    case 'thinking':
      return [{ kind: 'thinking', text: step.text }];
    case 'message':
      return [{ kind: 'message', markdown: step.markdown }];
    case 'command': {
      const status = step.exitCode === null ? 'in_progress' : step.exitCode === 0 ? 'completed' : 'failed';
      return [
        {
          kind: 'tool_call',
          callId,
          toolKind: 'command',
          title: step.command,
          input: { command: step.command },
          status,
          mcpServer: null,
        },
        { kind: 'tool_result', callId, status, output: step.output, exitCode: step.exitCode, durationMs: step.durationMs },
      ];
    }
    case 'fileChange':
      return [
        {
          kind: 'file_change',
          path: step.path,
          change: step.change,
          previousPath: null,
          additions: step.additions,
          deletions: step.deletions,
        },
      ];
    case 'usage':
      return [{ kind: 'usage', tokens: step.tokens, model: null }];
    case 'error':
      return [{ kind: 'error', message: step.text, code: null }];
  }
}

/** A short "now doing" line from the latest step, as the hub derives it. */
function nowDoing(steps: AuthoredStep[]): string | null {
  for (let i = steps.length - 1; i >= 0; i -= 1) {
    const step = steps[i];
    switch (step?.kind) {
      case 'command':
        return step.command;
      case 'message':
        return firstLine(step.markdown);
      case 'thinking':
      case 'error':
        return step.text;
      case 'fileChange':
        return `${step.change === 'added' ? 'Adding' : step.change === 'deleted' ? 'Deleting' : 'Editing'} ${step.path}`;
      default:
        break;
    }
  }
  return null;
}

interface DemoJob {
  view: JobView;
  steps: StepView[];
}

function job(input: AuthoredJob): DemoJob {
  const authored = [...input.steps];
  if (input.conclusion !== undefined) {
    // The report is the attempt's last message; it goes before the closing lifecycle note.
    const last = authored[authored.length - 1];
    const index = last?.kind === 'lifecycle' ? authored.length - 1 : authored.length;
    authored.splice(index, 0, { kind: 'message', at: input.finishedAt ?? input.lastActivityAt, markdown: input.conclusion });
  }
  let seq = 0;
  const steps: StepView[] = authored.flatMap((step, index) =>
    payloads(step, `call-${input.id}-${index + 1}`).map((payload) => {
      seq += 1;
      return { job: input.id, attempt: 1, seq, nodeTime: step.at, truncated: false, untrusted: payload };
    }),
  );
  const messages = authored.filter((step) => step.kind === 'message');
  const lastMessage = messages[messages.length - 1];
  const started = input.startedAt === null ? null : Date.parse(input.startedAt);
  const end = input.finishedAt === null ? Date.parse(DEMO_NOW) : Date.parse(input.finishedAt);
  const view: JobView = {
    id: input.id,
    task: input.task,
    title: input.title,
    agent: input.agent.name,
    runtime: input.agent.runtime,
    model: input.agent.model,
    node: input.node,
    targetNode: null,
    workingDirectory: null,
    commit: demoCommit(input.id),
    local: demoLocal(input.id),
    files: demoFiles(input.id),
    state: input.state,
    outcome: input.outcome ?? null,
    nodeOutcome: input.nodeOutcome ?? null,
    verdict: input.verdict,
    checks: demoCounts(input.id, input.state === 'finished'),
    question: demoQuestion(input.id),
    continues: demoContinues(input.id),
    attempts: input.state === 'queued' ? 0 : 1,
    queuedAt: input.queuedAt,
    startedAt: input.startedAt,
    finishedAt: input.finishedAt,
    durationMs: started === null ? null : end - started,
    lastActivityAt: input.lastActivityAt,
    quietSince: input.quietSince ?? null,
    tokens: input.tokens,
    // Per-request records arrive with the transcript or telemetry, after the job.
    usage:
      input.tokens === null
        ? { source: 'none', reconciled: null }
        : input.state === 'finished'
          ? { source: 'per_request', reconciled: true }
          : { source: 'totals_only', reconciled: null },
    waitingFor: input.waitingFor ?? null,
    lastRejection: null,
    stop: input.stop ?? null,
    untrusted: {
      nowDoing: input.state === 'finished' ? null : nowDoing(authored),
      verdictSummary: input.verdict === null || input.conclusion === undefined ? null : firstLine(input.conclusion),
      error: input.error ?? null,
      finalMessage: lastMessage?.kind === 'message' ? lastMessage.markdown : null,
      finalMessageTruncated: false,
    },
  };
  return { view, steps };
}

// ---------------------------------------------------------------------------
// An acceptance run in two rounds on two machines; its checks are in report.ts
// ---------------------------------------------------------------------------
const acceptGui: AgentRef = { name: 'accept-gui', runtime: 'codex', model: 'gpt-6.2-sol' };
const accept = (id: number, node: string, title: string, from: string, to: string | null, verdict: Verdict | null, doing: string, conclusion?: string) =>
  job({ id, task: 'task-accept', title, agent: acceptGui, node, state: to === null ? 'running' : 'finished', ...(to === null ? {} : { outcome: 'completed' as const }), verdict, queuedAt: at(from), startedAt: at(from), finishedAt: to === null ? null : at(to), lastActivityAt: to === null ? at('15:41:50') : at(to), tokens: tokens(402_000, 331_000, 12_400, 5_200), ...(conclusion === undefined ? {} : { conclusion }), steps: [{ kind: 'lifecycle', at: at(from), text: `Started on ${node} · lock acquired: screen` }, { kind: 'command', at: at(from), command: doing, exitCode: 0, durationMs: 41_000, output: 'ok' }] });
const ACCEPT_JOBS = [
  accept(1051, 'win-desktop', 'Sign-in survives closing the tab (Windows)', '14:36:10', '15:04:02', 'failed', 'node accept/run.mjs --check A7', 'Closing the last tab signs the user out (A1). The rest passed, is an old problem (A5) or needs an account (A6).'),
  accept(1052, 'mac-mini', 'Sign-in survives closing the tab (macOS)', '14:38:20', '15:05:11', 'failed', 'node accept/run.mjs --check A7', 'Same as on Windows: A1 fails, A5 is an old problem.'),
  accept(1054, 'win-desktop', 'Check what had not passed (Windows)', '15:31:00', null, null, 'node accept/idle.mjs --minutes 20'),
  accept(1055, 'mac-mini', 'Check what had not passed (macOS)', '15:30:10', null, null, 'node accept/run.mjs --check A6'),
];

// ---------------------------------------------------------------------------
// Task 1: Checkout flow regression on Android
// ---------------------------------------------------------------------------

const job1041 = job({
  id: 1041,
  task: 'task-checkout',
  title: 'Run checkout E2E on Android 15 emulator',
  state: 'finished',
  outcome: 'completed',
  verdict: 'failed',
  agent: androidTester,
  node: 'win-desktop',
  queuedAt: at('14:59:02'),
  startedAt: at('14:59:10'),
  finishedAt: at('15:13:48'),
  lastActivityAt: at('15:13:48'),
  tokens: tokens(612_400, 480_100, 18_700, 9_100),
  conclusion: `## Checkout crashes after applying a coupon

\`CouponCheckoutTest.applyCouponThenPay\` fails on the Android 15 emulator with a \`NullPointerException\` in \`CartSummaryView.renderTotals\` when the coupon has no discount amount.

- Reproduced in 3 of 3 runs.
- Not reproducible on 2.7.4.
- Suggested next step: bisect on a physical phone.`,
  steps: [
    { kind: 'lifecycle', at: at('14:59:10'), text: 'Started on win-desktop · lock acquired: emulator' },
    {
      kind: 'thinking',
      at: at('14:59:24'),
      text: 'Run the checkout E2E suite on the emulator first; it is the cheapest way to see whether 2.8.0-rc1 regressed.',
    },
    {
      kind: 'command',
      at: at('14:59:40'),
      command: './gradlew :app:connectedDebugAndroidTest --console=plain',
      exitCode: 1,
      durationMs: 612_000,
      output: `> Task :app:connectedDebugAndroidTest
Starting 14 tests on emulator-5554 - 15
com.example.shop.checkout.CouponCheckoutTest > applyCouponThenPay FAILED
    java.lang.NullPointerException: Attempt to invoke virtual method 'java.math.BigDecimal com.example.shop.cart.Discount.getAmount()' on a null object reference
        at com.example.shop.cart.CartSummaryView.renderTotals(CartSummaryView.kt:118)
        at com.example.shop.cart.CartSummaryView.bind(CartSummaryView.kt:64)
Tests on emulator-5554 - 15 failed: There was 1 failure(s).
14 tests completed, 1 failed
BUILD FAILED in 10m 12s`,
    },
    {
      kind: 'command',
      at: at('15:10:02'),
      command: './gradlew :app:connectedDebugAndroidTest -Pandroid.testInstrumentationRunnerArguments.class=com.example.shop.checkout.CouponCheckoutTest --console=plain',
      exitCode: 1,
      durationMs: 198_000,
      output: `Starting 3 tests on emulator-5554 - 15
com.example.shop.checkout.CouponCheckoutTest > applyCouponThenPay FAILED
3 tests completed, 1 failed
BUILD FAILED in 3m 18s`,
    },
    { kind: 'message', at: at('15:13:40'), markdown: 'Crash is deterministic on the emulator. Writing the conclusion.' },
    { kind: 'lifecycle', at: at('15:13:48'), text: 'Finished · verdict failed · lock released: emulator' },
  ],
});

const job1042 = job({
  id: 1042,
  task: 'task-checkout',
  title: 'Bisect coupon crash on physical phone',
  state: 'running',
  verdict: null,
  agent: androidTester,
  node: 'win-laptop',
  queuedAt: at('15:14:30'),
  startedAt: at('15:15:02'),
  finishedAt: null,
  lastActivityAt: at('15:42:21'),
  tokens: tokens(1_486_200, 1_204_800, 48_900, 21_300),
  steps: [
    { kind: 'lifecycle', at: at('15:15:02'), text: 'Started on win-laptop · lock acquired: phone' },
    { kind: 'lifecycle', at: at('15:15:04'), text: 'Worktree ready at C:\\qarig\\wt\\shop-app\\job-1042 (2.8.0-rc1)' },
    {
      kind: 'thinking',
      at: at('15:15:20'),
      text: 'Job #1041 saw an NPE in CartSummaryView after applying a coupon on the emulator. Confirm it on the physical phone first, then bisect between 2.7.4 and 2.8.0-rc1 with the coupon test as the oracle.',
    },
    {
      kind: 'command',
      at: at('15:15:31'),
      command: 'adb devices -l',
      exitCode: 0,
      durationMs: 1_200,
      output: `List of devices attached
DP8X0042    device usb:1-1 product:demo_phone model:DP_8 device:dp8 transport_id:3`,
    },
    {
      kind: 'command',
      at: at('15:16:02'),
      command: 'git log --oneline v2.7.4..v2.8.0-rc1 -- app/src/main/java/com/example/shop/checkout app/src/main/java/com/example/shop/cart | measure -Line',
      exitCode: 0,
      durationMs: 900,
      output: 'Lines\n-----\n   23',
    },
    {
      kind: 'thinking',
      at: at('15:16:40'),
      text: '23 commits touch checkout or cart. A bisect should need about 5 test runs; each run is build + install + 3 instrumented tests.',
    },
    {
      kind: 'command',
      at: at('15:17:05'),
      command: './gradlew :app:assembleDebug :app:assembleDebugAndroidTest --console=plain',
      exitCode: 0,
      durationMs: 192_000,
      output: `> Task :app:preBuild UP-TO-DATE
> Task :app:compileDebugKotlin
> Task :app:mergeDebugResources
> Task :app:packageDebug
> Task :app:assembleDebug
> Task :app:compileDebugAndroidTestKotlin
> Task :app:packageDebugAndroidTest
> Task :app:assembleDebugAndroidTest
BUILD SUCCESSFUL in 3m 12s
48 actionable tasks: 31 executed, 17 up-to-date`,
    },
    {
      kind: 'command',
      at: at('15:20:31'),
      command: 'adb install -r -t app/build/outputs/apk/debug/app-debug.apk',
      exitCode: 0,
      durationMs: 14_000,
      output: 'Performing Streamed Install\nSuccess',
    },
    {
      kind: 'command',
      at: at('15:21:10'),
      command: 'adb shell am instrument -w -e class com.example.shop.checkout.CouponCheckoutTest com.example.shop.test/androidx.test.runner.AndroidJUnitRunner',
      exitCode: 1,
      durationMs: 48_000,
      output: `com.example.shop.checkout.CouponCheckoutTest:.
Error in applyCouponThenPay(com.example.shop.checkout.CouponCheckoutTest):
java.lang.NullPointerException: Attempt to invoke virtual method 'java.math.BigDecimal com.example.shop.cart.Discount.getAmount()' on a null object reference
	at com.example.shop.cart.CartSummaryView.renderTotals(CartSummaryView.kt:118)
	at com.example.shop.cart.CartSummaryView.bind(CartSummaryView.kt:64)
	at com.example.shop.checkout.CheckoutFragment.onCartChanged(CheckoutFragment.kt:211)
.
Time: 41.87

FAILURES!!!
Tests run: 3,  Failures: 1`,
    },
    {
      kind: 'message',
      at: at('15:22:02'),
      markdown: 'Reproduced on the phone: same NPE in `CartSummaryView.renderTotals`. Starting the bisect.',
    },
    {
      kind: 'command',
      at: at('15:22:15'),
      command: 'git bisect start v2.8.0-rc1 v2.7.4',
      exitCode: 0,
      durationMs: 700,
      output: `Bisecting: 11 revisions left to test after this (roughly 4 steps)
[9c41e07] Move discount calculation into CartRepository`,
    },
    {
      kind: 'fileChange',
      at: at('15:22:40'),
      path: 'scripts/bisect-coupon.ps1',
      change: 'added',
      additions: 18,
      deletions: 0,
    },
    {
      kind: 'command',
      at: at('15:23:05'),
      command: 'pwsh scripts/bisect-coupon.ps1 -Commit 9c41e07',
      exitCode: 1,
      durationMs: 401_000,
      output: `BUILD SUCCESSFUL in 2m 51s
Performing Streamed Install
Success
Tests run: 3,  Failures: 1
verdict: bad`,
    },
    {
      kind: 'command',
      at: at('15:29:50'),
      command: 'git bisect bad',
      exitCode: 0,
      durationMs: 600,
      output: `Bisecting: 5 revisions left to test after this (roughly 3 steps)
[3d8be21] Cache coupon lookups per session`,
    },
    {
      kind: 'command',
      at: at('15:30:10'),
      command: 'pwsh scripts/bisect-coupon.ps1 -Commit 3d8be21',
      exitCode: 0,
      durationMs: 302_000,
      output: `BUILD SUCCESSFUL in 2m 37s
Performing Streamed Install
Success
OK (3 tests)
verdict: good`,
    },
    {
      kind: 'command',
      at: at('15:35:15'),
      command: 'git bisect good',
      exitCode: 0,
      durationMs: 600,
      output: `Bisecting: 2 revisions left to test after this (roughly 1 step)
[b72f0d4] Drop null check in Discount mapper`,
    },
    {
      kind: 'thinking',
      at: at('15:35:30'),
      text: 'b72f0d4 removes a null check in the Discount mapper, which matches the stack trace. Keep bisecting to confirm instead of assuming.',
    },
    {
      kind: 'usage',
      at: at('15:35:40'),
      tokens: tokens(1_311_000, 1_120_400, 42_600, 18_900),
    },
    {
      kind: 'error',
      at: at('15:36:02'),
      text: "adb: device 'DP8X0042' not found. The phone disconnected; retrying in 10s.",
    },
    {
      kind: 'command',
      at: at('15:36:14'),
      command: 'adb wait-for-device; adb devices',
      exitCode: 0,
      durationMs: 11_800,
      output: `List of devices attached
DP8X0042    device`,
    },
    {
      kind: 'message',
      at: at('15:36:45'),
      markdown: `### Bisect progress

| Commit | Subject | Result |
| --- | --- | --- |
| \`9c41e07\` | Move discount calculation into CartRepository | bad |
| \`3d8be21\` | Cache coupon lookups per session | good |
| \`b72f0d4\` | Drop null check in Discount mapper | testing |

Likely culprit: \`b72f0d4\`. Confirming before I write the conclusion.`,
    },
    {
      kind: 'fileChange',
      at: at('15:37:00'),
      path: 'scripts/bisect-coupon.ps1',
      change: 'modified',
      additions: 3,
      deletions: 1,
    },
    { kind: 'lifecycle', at: at('15:37:02'), text: 'Phone still locked by this job after reconnect' },
    {
      kind: 'command',
      at: at('15:40:05'),
      command:
        'pwsh scripts/bisect-coupon.ps1 -Commit b72f0d4 -Gradle "./gradlew :app:connectedDebugAndroidTest -Pandroid.testInstrumentationRunnerArguments.class=com.example.shop.checkout.CouponCheckoutTest --no-daemon --console=plain"',
      exitCode: null,
      durationMs: null,
      output: `> Task :app:compileDebugKotlin
> Task :app:mergeDebugResources
> Task :app:packageDebug
> Task :app:compileDebugAndroidTestKotlin
> Task :app:connectedDebugAndroidTest
Starting 3 tests on DP_8 - 15`,
    },
  ],
});

const job1043 = job({
  id: 1043,
  task: 'task-checkout',
  title: 'Verify coupon fix on physical phone',
  state: 'queued',
  verdict: null,
  agent: androidTester,
  node: null,
  queuedAt: at('15:31:12'),
  startedAt: null,
  finishedAt: null,
  lastActivityAt: at('15:31:12'),
  waitingFor: { reason: 'resource', resource: 'phone', node: 'win-laptop', heldBy: 1042, resetsAt: null },
  tokens: null,
  steps: [
    { kind: 'lifecycle', at: at('15:31:12'), text: 'Queued by the orchestrator' },
    { kind: 'lifecycle', at: at('15:31:12'), text: 'Waiting for phone on win-laptop (held by #1042)' },
  ],
});

// ---------------------------------------------------------------------------
// Task 2: Release 2.8 smoke test across platforms
// ---------------------------------------------------------------------------

const job1036 = job({
  id: 1036,
  task: 'task-release',
  title: 'Smoke test web checkout in Chromium and Firefox',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: webReviewer,
  node: 'win-desktop',
  queuedAt: at('14:21:40'),
  startedAt: at('14:22:01'),
  finishedAt: at('14:49:02'),
  lastActivityAt: at('14:49:02'),
  tokens: tokens(2_104_500, 1_876_000, 61_200, 14_800),
  conclusion: `## Web checkout on 2.8: passed in Chromium and Firefox

All 12 smoke scenarios pass on both engines after one flaky assertion in the new suite was fixed. No product bugs found.

| Scenario | Chromium | Firefox |
| --- | --- | --- |
| Guest checkout | passed | passed |
| Signed-in checkout | passed | passed |
| Coupon \`SAVE10\` | passed | passed (was flaky) |
| Declined card shows an error | passed | passed |

### Changes
- Added \`e2e/smoke/checkout.smoke.spec.ts\` (12 tests).
- The coupon assertion now waits for the discount row; 30 of 30 reruns passed.

### Not covered
- Safari runs separately in #1037.`,
  steps: [
    { kind: 'lifecycle', at: at('14:22:01'), text: 'Started on win-desktop' },
    { kind: 'lifecycle', at: at('14:22:03'), text: 'Worktree ready at C:\\qarig\\wt\\shop-web\\job-1036 (release/2.8)' },
    {
      kind: 'thinking',
      at: at('14:22:15'),
      text: 'Smoke-test the checkout journey on the 2.8 release build in Chromium and Firefox: guest checkout, signed-in checkout, a coupon, and the declined-card path.',
    },
    {
      kind: 'command',
      at: at('14:22:40'),
      command: 'pnpm install --frozen-lockfile',
      exitCode: 0,
      durationMs: 41_000,
      output: `Lockfile is up to date, resolution step is skipped
Packages: +1184
Progress: resolved 1184, reused 1184, downloaded 0, added 1184, done
Done in 41.2s`,
    },
    {
      kind: 'command',
      at: at('14:23:30'),
      command: 'pnpm build',
      exitCode: 0,
      durationMs: 62_000,
      output: `building for production...
✓ 1423 modules transformed.
dist/index.html                  0.71 kB │ gzip:   0.40 kB
dist/assets/index-4f1c2a.css    38.12 kB │ gzip:   7.95 kB
dist/assets/index-9be07d.js    412.31 kB │ gzip: 128.40 kB
✓ built in 58.71s`,
    },
    {
      kind: 'thinking',
      at: at('14:24:35'),
      text: 'No existing smoke suite covers coupons on Firefox. Add one focused spec file instead of touching the full E2E suite.',
    },
    {
      kind: 'fileChange',
      at: at('14:25:50'),
      path: 'e2e/smoke/checkout.smoke.spec.ts',
      change: 'added',
      additions: 64,
      deletions: 0,
    },
    {
      kind: 'command',
      at: at('14:26:10'),
      command: 'pnpm preview --port 4180',
      exitCode: 0,
      durationMs: 2_000,
      output: '  ➜  Local:   http://localhost:4180/',
    },
    {
      kind: 'command',
      at: at('14:26:40'),
      command: 'npx playwright test e2e/smoke --project=chromium --reporter=line',
      exitCode: 0,
      durationMs: 134_000,
      output: `Running 12 tests using 4 workers
[12/12] [chromium] › checkout.smoke.spec.ts:88:3 › declined card › shows an error
  12 passed (2.2m)`,
    },
    {
      kind: 'command',
      at: at('14:29:05'),
      command: 'npx playwright test e2e/smoke --project=firefox --reporter=line',
      exitCode: 1,
      durationMs: 160_000,
      output: `Running 12 tests using 4 workers
  1) [firefox] › checkout.smoke.spec.ts:41:3 › coupon › applies SAVE10

    Error: Timed out 5000ms waiting for expect(locator).toHaveText(expected)
    Locator: getByTestId('discount-row')
    Expected string: "−$4.20"
    Received string: ""

  1 failed
  11 passed (2.7m)`,
    },
    {
      kind: 'thinking',
      at: at('14:31:50'),
      text: 'The discount row animates in. Check whether this is a flaky assertion or a real Firefox bug by rerunning that test 10 times with traces.',
    },
    {
      kind: 'command',
      at: at('14:32:05'),
      command: 'npx playwright test checkout.smoke.spec.ts:41 --project=firefox --repeat-each=10 --trace=on',
      exitCode: 0,
      durationMs: 90_000,
      output: `Running 10 tests using 4 workers
  10 passed (1.5m)`,
    },
    {
      kind: 'thinking',
      at: at('14:33:40'),
      text: '10 of 10 passed: the assertion ran before the row was visible. Wait for the row before reading its text.',
    },
    {
      kind: 'fileChange',
      at: at('14:34:10'),
      path: 'e2e/smoke/checkout.smoke.spec.ts',
      change: 'modified',
      additions: 3,
      deletions: 2,
    },
    {
      kind: 'command',
      at: at('14:34:30'),
      command: 'npx playwright test e2e/smoke --project=chromium --project=firefox --repeat-each=3',
      exitCode: 0,
      durationMs: 354_000,
      output: `Running 72 tests using 4 workers
  72 passed (5.9m)`,
    },
    {
      kind: 'command',
      at: at('14:40:40'),
      command: 'pnpm lint e2e/smoke',
      exitCode: 0,
      durationMs: 9_000,
      output: 'No problems found.',
    },
    {
      kind: 'usage',
      at: at('14:41:00'),
      tokens: tokens(1_920_000, 1_710_300, 52_400, 12_100),
    },
    {
      kind: 'command',
      at: at('14:41:30'),
      command: 'git diff --stat',
      exitCode: 0,
      durationMs: 300,
      output: ` e2e/smoke/checkout.smoke.spec.ts | 65 +++++++++++++++++++++
 1 file changed, 65 insertions(+)`,
    },
    {
      kind: 'command',
      at: at('14:42:05'),
      command: 'git commit -am "test(e2e): add 2.8 checkout smoke suite"',
      exitCode: 0,
      durationMs: 1_100,
      output: `[qarig/job-1036 7e21c90] test(e2e): add 2.8 checkout smoke suite
 1 file changed, 65 insertions(+)`,
    },
    {
      kind: 'message',
      at: at('14:48:40'),
      markdown: 'All scenarios pass on both engines. Writing the conclusion.',
    },
    { kind: 'lifecycle', at: at('14:49:02'), text: 'Finished · verdict passed · worktree kept' },
  ],
});

const job1037 = job({
  id: 1037,
  task: 'task-release',
  title: 'Smoke test web checkout in Safari',
  state: 'running',
  verdict: null,
  agent: webReviewer,
  node: 'mac-mini',
  queuedAt: at('14:21:40'),
  startedAt: at('15:18:30'),
  finishedAt: null,
  lastActivityAt: at('15:28:10'),
  quietSince: at('15:38:10'),
  tokens: tokens(903_300, 760_000, 22_400, 6_000),
  steps: [
    { kind: 'lifecycle', at: at('15:18:30'), text: 'Started on mac-mini · lock acquired: screen' },
    {
      kind: 'command',
      at: at('15:19:10'),
      command: 'pnpm install --frozen-lockfile && pnpm build',
      exitCode: 0,
      durationMs: 118_000,
      output: 'Done in 39.8s\n✓ built in 71.20s',
    },
    {
      kind: 'command',
      at: at('15:21:20'),
      command: 'pnpm preview --port 4180',
      exitCode: 0,
      durationMs: 2_000,
      output: '  ➜  Local:   http://localhost:4180/',
    },
    {
      kind: 'command',
      at: at('15:26:40'),
      command: 'npx playwright test e2e/smoke --project=webkit-safari --reporter=line',
      exitCode: 1,
      durationMs: 6_000,
      output: `Error: Safari WebDriver is not enabled.
Run "safaridriver --enable" once as an administrator.`,
    },
    {
      kind: 'thinking',
      at: at('15:27:55'),
      text: 'Remote automation is disabled on this Mac. Enable safaridriver, then rerun the suite.',
    },
    {
      kind: 'command',
      at: at('15:28:10'),
      command: 'sudo safaridriver --enable',
      exitCode: null,
      durationMs: null,
      output: 'Password:',
    },
  ],
});

const job1038 = job({
  id: 1038,
  task: 'task-release',
  title: 'Smoke test Android release build',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-laptop',
  queuedAt: at('14:21:40'),
  startedAt: at('14:24:05'),
  finishedAt: at('14:58:11'),
  lastActivityAt: at('14:58:11'),
  tokens: tokens(744_000, 598_000, 25_300, 11_800),
  conclusion: `## Android 2.8.0-rc1 release build: smoke test passed

18 of 18 smoke tests passed on the phone. Cold start 1.4 s (2.7.4: 1.5 s). No new warnings in logcat.`,
  steps: [
    { kind: 'lifecycle', at: at('14:24:05'), text: 'Started on win-laptop · lock acquired: phone' },
    {
      kind: 'command',
      at: at('14:25:00'),
      command: './gradlew :app:assembleRelease :app:connectedReleaseAndroidTest --console=plain',
      exitCode: 0,
      durationMs: 1_812_000,
      output: 'Starting 18 tests on DP_8 - 15\nFinished 18 tests on DP_8 - 15\nBUILD SUCCESSFUL in 30m 12s',
    },
    { kind: 'lifecycle', at: at('14:58:11'), text: 'Finished · verdict passed · lock released: phone' },
  ],
});

// ---------------------------------------------------------------------------
// Task 3: Flaky login test investigation
// ---------------------------------------------------------------------------

const job1031 = job({
  id: 1031,
  task: 'task-login',
  title: 'Run LoginTest 50 times and collect failures',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-desktop',
  queuedAt: at('11:06:10'),
  startedAt: at('11:06:30'),
  finishedAt: at('11:41:15'),
  lastActivityAt: at('11:41:15'),
  tokens: tokens(1_102_000, 950_000, 31_800, 15_500),
  conclusion: `## LoginTest fails 3 times in 50 runs

All 3 failures time out in \`awaitTokenRefresh()\` while a refresh started by the splash screen is still in flight. Likely a race between the two refresh calls.`,
  steps: [
    { kind: 'lifecycle', at: at('11:06:30'), text: 'Started on win-desktop · lock acquired: emulator' },
    {
      kind: 'command',
      at: at('11:07:00'),
      command: 'pwsh scripts/repeat-test.ps1 -Class LoginTest -Times 50',
      exitCode: 0,
      durationMs: 1_980_000,
      output: 'Run 1..50 complete\npassed: 47\nfailed: 3 (runs 12, 29, 44)',
    },
    { kind: 'lifecycle', at: at('11:41:15'), text: 'Finished · verdict passed' },
  ],
});

const job1032 = job({
  id: 1032,
  task: 'task-login',
  title: 'Draft fix for token refresh race',
  state: 'finished',
  outcome: 'stopped',
  verdict: null,
  agent: webReviewer,
  node: 'win-desktop',
  queuedAt: at('11:42:00'),
  startedAt: at('11:42:20'),
  finishedAt: at('12:02:05'),
  lastActivityAt: at('12:02:05'),
  tokens: tokens(214_600, 160_000, 7_900, 1_200),
  stop: { requestedAt: at('12:02:00'), requestedBy: 'board', reason: null },
  steps: [
    { kind: 'lifecycle', at: at('11:42:20'), text: 'Started on win-desktop' },
    {
      kind: 'thinking',
      at: at('11:43:00'),
      text: 'Serialize token refreshes behind a single in-flight promise in AuthRepository.',
    },
    {
      kind: 'fileChange',
      at: at('11:51:30'),
      path: 'app/src/main/java/com/example/shop/auth/AuthRepository.kt',
      change: 'modified',
      additions: 21,
      deletions: 9,
    },
    { kind: 'lifecycle', at: at('12:02:05'), text: 'Stopped by you · worktree kept' },
  ],
});

const job1033 = job({
  id: 1033,
  task: 'task-login',
  title: 'Review retry patch for LoginTest',
  state: 'finished',
  outcome: 'completed',
  verdict: 'blocked',
  agent: webReviewer,
  node: 'local',
  queuedAt: at('12:04:30'),
  startedAt: at('12:05:00'),
  finishedAt: at('12:19:40'),
  lastActivityAt: at('12:19:40'),
  tokens: tokens(96_300, 60_200, 3_100, 400),
  conclusion: `## Blocked: patch branch is not on the remote

\`fix/login-retry\` does not exist on \`origin\`, so there is nothing to review. Push the branch (or attach the patch) and rerun this job.`,
  steps: [
    { kind: 'lifecycle', at: at('12:05:00'), text: 'Started on local' },
    {
      kind: 'command',
      at: at('12:05:20'),
      command: 'git fetch origin fix/login-retry',
      exitCode: 128,
      durationMs: 2_400,
      output: "fatal: couldn't find remote ref fix/login-retry",
    },
    { kind: 'error', at: at('12:05:23'), text: 'Branch fix/login-retry not found on origin' },
    { kind: 'lifecycle', at: at('12:19:40'), text: 'Finished · verdict blocked' },
  ],
});

// ---------------------------------------------------------------------------
// Task 4: Docs site link audit
// ---------------------------------------------------------------------------

const job1046 = job({
  id: 1046,
  task: 'task-docs',
  title: 'Crawl docs site and list broken links',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: geminiDocs,
  node: 'local',
  queuedAt: at('15:20:30'),
  startedAt: at('15:20:41'),
  finishedAt: at('15:33:02'),
  lastActivityAt: at('15:33:02'),
  tokens: tokens(388_000, 0, 12_600, 0),
  conclusion: `## Found 7 broken links on 4 pages

| Page | Broken links |
| --- | --- |
| \`guide/install.md\` | 2 |
| \`guide/upgrade.md\` | 1 |
| \`reference/cli.md\` | 3 |
| \`faq.md\` | 1 |`,
  steps: [
    { kind: 'lifecycle', at: at('15:20:41'), text: 'Started on local' },
    {
      kind: 'command',
      at: at('15:21:00'),
      command: 'pnpm docs:build && npx linkinator ./docs/.vitepress/dist --recurse --skip "^https?://(?!docs\\.example\\.com)"',
      exitCode: 1,
      durationMs: 410_000,
      output: 'Scanned 214 links on 38 pages\n7 broken links found',
    },
    { kind: 'lifecycle', at: at('15:33:02'), text: 'Finished · verdict passed' },
  ],
});

const job1047 = job({
  id: 1047,
  task: 'task-docs',
  title: 'Fix the 7 broken links in docs',
  state: 'running',
  verdict: null,
  agent: geminiDocs,
  node: 'local',
  queuedAt: at('15:33:20'),
  startedAt: at('15:34:02'),
  finishedAt: null,
  lastActivityAt: at('15:41:52'),
  tokens: tokens(126_400, 0, 4_100, 0),
  steps: [
    { kind: 'lifecycle', at: at('15:34:02'), text: 'Started on local' },
    {
      kind: 'thinking',
      at: at('15:34:30'),
      text: 'Most links point to pages moved in the 2.6 docs restructure. Map old paths to new ones before editing.',
    },
    {
      kind: 'fileChange',
      at: at('15:38:12'),
      path: 'docs/guide/upgrade.md',
      change: 'modified',
      additions: 1,
      deletions: 1,
    },
    {
      kind: 'fileChange',
      at: at('15:41:52'),
      path: 'docs/guide/install.md',
      change: 'modified',
      additions: 2,
      deletions: 2,
    },
  ],
});

// ---------------------------------------------------------------------------
// Task 5 (yesterday, idle for more than 6 hours: starts collapsed)
// ---------------------------------------------------------------------------

const job1027 = job({
  id: 1027,
  task: 'task-perf',
  title: 'Profile cold start on the release build',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-laptop',
  queuedAt: at('17:40:40', 1),
  startedAt: at('17:41:00', 1),
  finishedAt: at('18:12:30', 1),
  lastActivityAt: at('18:12:30', 1),
  tokens: tokens(402_000, 330_000, 11_200, 4_800),
  conclusion: `## Cold start is 1.4 s on 2.8.0-rc1

Median of 20 runs on the phone; 2.7.4 measured 1.5 s with the same script.`,
  steps: [
    { kind: 'lifecycle', at: at('17:41:00', 1), text: 'Started on win-laptop · lock acquired: phone' },
    {
      kind: 'command',
      at: at('17:42:10', 1),
      command: 'pwsh scripts/cold-start.ps1 -Runs 20',
      exitCode: 0,
      durationMs: 1_790_000,
      output: 'runs: 20\nmedian: 1412 ms\np90: 1530 ms',
    },
    { kind: 'lifecycle', at: at('18:12:30', 1), text: 'Finished · verdict passed · lock released: phone' },
  ],
});

const job1028 = job({
  id: 1028,
  task: 'task-perf',
  title: 'Compare startup traces with 2.7.4',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: webReviewer,
  node: 'win-desktop',
  queuedAt: at('18:12:50', 1),
  startedAt: at('18:13:00', 1),
  finishedAt: at('18:55:10', 1),
  lastActivityAt: at('18:55:10', 1),
  tokens: tokens(512_000, 401_000, 14_900, 3_100),
  conclusion: `## No startup regression

The 2.8 trace spends 60 ms less in dependency injection; nothing else moved by more than 10 ms.`,
  steps: [
    { kind: 'lifecycle', at: at('18:13:00', 1), text: 'Started on win-desktop' },
    {
      kind: 'command',
      at: at('18:14:00', 1),
      command: 'python tools/trace_diff.py traces/2.7.4.perfetto traces/2.8.0-rc1.perfetto',
      exitCode: 0,
      durationMs: 38_000,
      output: 'DI graph: -61 ms\nfirst frame: -4 ms\nother phases: within 10 ms',
    },
    { kind: 'lifecycle', at: at('18:55:10', 1), text: 'Finished · verdict passed' },
  ],
});

// ---------------------------------------------------------------------------
// Earlier tasks (older than 3 days): only reachable through GET /api/v1/tasks
// ---------------------------------------------------------------------------

const job1011 = job({
  id: 1011,
  task: 'task-i18n',
  title: 'Extract checkout strings to resources',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-desktop',
  queuedAt: at('10:01:40', 4),
  startedAt: at('10:02:00', 4),
  finishedAt: at('10:31:20', 4),
  lastActivityAt: at('10:31:20', 4),
  tokens: tokens(288_000, 210_000, 9_400, 2_200),
  conclusion: '## Moved 64 strings into `strings.xml`',
  steps: [{ kind: 'lifecycle', at: at('10:02:00', 4), text: 'Started on win-desktop' }],
});

const job1012 = job({
  id: 1012,
  task: 'task-i18n',
  title: 'Machine-translate strings into 12 locales',
  state: 'finished',
  outcome: 'timeout',
  verdict: null,
  agent: androidTester,
  node: 'win-desktop',
  queuedAt: at('10:31:40', 4),
  startedAt: at('10:32:00', 4),
  finishedAt: at('11:32:00', 4),
  lastActivityAt: at('11:20:12', 4),
  tokens: tokens(940_000, 810_000, 30_100, 8_800),
  stop: { requestedAt: at('11:32:00', 4), requestedBy: 'timeout', reason: 'timeoutS 3600 reached' },
  steps: [
    { kind: 'lifecycle', at: at('10:32:00', 4), text: 'Started on win-desktop' },
    { kind: 'thinking', at: at('10:33:00', 4), text: 'Translate locale by locale and check placeholders after each one.' },
  ],
});

const job1013 = job({
  id: 1013,
  task: 'task-i18n',
  title: 'Check RTL layouts on the emulator',
  state: 'finished',
  outcome: 'lost',
  nodeOutcome: 'completed',
  verdict: null,
  agent: androidTester,
  node: 'win-desktop',
  queuedAt: at('11:34:40', 4),
  startedAt: at('11:35:00', 4),
  finishedAt: at('12:10:00', 4),
  lastActivityAt: at('11:52:40', 4),
  tokens: tokens(120_000, 90_000, 3_900, 1_000),
  steps: [{ kind: 'lifecycle', at: at('11:35:00', 4), text: 'Started on win-desktop · lock acquired: emulator' }],
});

const job1014 = job({
  id: 1014,
  task: 'task-i18n',
  title: 'Review translated strings for tone',
  state: 'finished',
  outcome: 'agent_error',
  verdict: null,
  agent: webReviewer,
  node: 'local',
  queuedAt: at('12:14:40', 4),
  startedAt: at('12:15:00', 4),
  finishedAt: at('12:19:30', 4),
  lastActivityAt: at('12:19:30', 4),
  tokens: tokens(41_000, 20_000, 1_200, 300),
  error: 'The agent exited with code 1 before it reported a verdict',
  steps: [
    { kind: 'lifecycle', at: at('12:15:00', 4), text: 'Started on local' },
    { kind: 'error', at: at('12:19:30', 4), text: 'The agent exited with code 1 before it reported a verdict' },
  ],
});

const job1006 = job({
  id: 1006,
  task: 'task-deps',
  title: 'Upgrade Gradle to 9.2',
  state: 'finished',
  outcome: 'completed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-desktop',
  queuedAt: at('09:10:00', 5),
  startedAt: at('09:10:20', 5),
  finishedAt: at('09:48:05', 5),
  lastActivityAt: at('09:48:05', 5),
  tokens: tokens(330_000, 270_000, 10_100, 3_300),
  conclusion: '## Gradle 9.2: build and unit tests pass',
  steps: [{ kind: 'lifecycle', at: at('09:10:20', 5), text: 'Started on win-desktop' }],
});

// ---------------------------------------------------------------------------
// Tasks and nodes
// ---------------------------------------------------------------------------

const ALL_JOBS: DemoJob[] = [
  ...ACCEPT_JOBS,
  job1041,
  job1042,
  job1043,
  job1036,
  job1037,
  job1038,
  job1031,
  job1032,
  job1033,
  job1046,
  job1047,
  job1027,
  job1028,
  job1011,
  job1012,
  job1013,
  job1014,
  job1006,
];

/** Task counts over all of a task's jobs, as the hub reports them. */
export function taskCounts(jobs: readonly JobView[]): TaskCounts {
  const counts: TaskCounts = { total: 0, queued: 0, active: 0, quiet: 0, finished: 0, byOutcome: {}, byVerdict: {} };
  for (const view of jobs) {
    counts.total += 1;
    if (view.state === 'queued') counts.queued += 1;
    else if (view.state === 'finished') counts.finished += 1;
    else counts.active += 1;
    if (view.state === 'running' && view.quietSince !== null) counts.quiet += 1;
    if (view.outcome !== null) counts.byOutcome[view.outcome] = (counts.byOutcome[view.outcome] ?? 0) + 1;
    if (view.state === 'finished' && view.verdict !== null) {
      counts.byVerdict[view.verdict] = (counts.byVerdict[view.verdict] ?? 0) + 1;
    }
  }
  return counts;
}

/** The latest change of any of the jobs (the hub's `TaskView.lastActivityAt`). */
export function latestChange(jobs: readonly JobView[]): string | null {
  let latest: number | null = null;
  for (const view of jobs) {
    for (const value of [view.queuedAt, view.startedAt, view.finishedAt, view.lastActivityAt, view.quietSince]) {
      if (value !== null) latest = Math.max(latest ?? Number.NEGATIVE_INFINITY, Date.parse(value));
    }
  }
  return latest === null ? null : new Date(latest).toISOString();
}

interface AuthoredTask {
  id: string;
  title: string;
  dispatcher: TaskView['dispatcher'];
  createdAt: string;
}

const claudeSession = (sessionId: string): TaskView['dispatcher'] => ({ kind: 'claude-code', sessionId, turnId: null });

const TASKS: AuthoredTask[] = [
  { id: 'task-accept', title: 'MR 128: stay signed in after closing the tab', dispatcher: claudeSession('sess-88ab02'), createdAt: at('14:35:40') },
  {
    id: 'task-checkout',
    title: 'Checkout flow regression on Android',
    dispatcher: claudeSession('sess-7f3a21'),
    createdAt: at('14:58:40'),
  },
  {
    id: 'task-release',
    title: 'Release 2.8 smoke test across platforms',
    dispatcher: claudeSession('sess-52c0e9'),
    createdAt: at('14:20:12'),
  },
  {
    id: 'task-login',
    title: 'Flaky login test investigation',
    dispatcher: claudeSession('sess-19bd44'),
    createdAt: at('11:05:30'),
  },
  {
    id: 'task-docs',
    title: 'Docs site link audit',
    dispatcher: claudeSession('sess-c8e170'),
    createdAt: at('15:20:05'),
  },
  {
    id: 'task-perf',
    title: 'Cold start profiling on Android',
    dispatcher: claudeSession('sess-0a4d93'),
    createdAt: at('17:40:10', 1),
  },
  {
    id: 'task-i18n',
    title: 'Translate checkout strings',
    dispatcher: { kind: 'codex', sessionId: 'thread-5b21e0', turnId: 'turn-3' },
    createdAt: at('10:01:10', 4),
  },
  {
    id: 'task-deps',
    title: 'Upgrade build tooling',
    dispatcher: { kind: 'cli', sessionId: null, turnId: null },
    createdAt: at('09:09:40', 5),
  },
];

const rateLimit = (
  runtime: Runtime,
  windowMinutes: number,
  usedPercent: number,
  resetsAt: string,
): NodeView['rateLimits'][number] => ({
  runtime,
  limitId: `${runtime}-${windowMinutes}m`,
  plan: null,
  windowMinutes,
  used: null,
  limit: null,
  usedPercent,
  resetsAt,
  observedAt: at('15:42:00'),
  status: null,
  credits: null,
  spendLimitReached: null,
  main: null,
});

const NODES: NodeView[] = [
  {
    name: 'win-desktop',
    os: 'Windows 11',
    platform: 'windows',
    online: true,
    local: false,
    priority: 30,
    maxParallel: 3,
    running: 1,
    acceptsNewWork: true,
    pausedReason: null,
    draining: false,
    tunnel: null,
    labels: [],
    resources: [{ name: 'screen', state: 'held', heldBy: 1054, locked: false }, { name: 'emulator', state: 'free', heldBy: null, locked: false }],
    commands: true,
    runtimes: [{ runtime: 'claude-code', installed: true, version: '2.1.357', loggedIn: true, billingMode: 'subscription', models: [], automaticModel: null }, { runtime: 'codex', installed: true, version: '0.180.0', loggedIn: true, billingMode: 'subscription', models: [], automaticModel: null }],
    rateLimits: [rateLimit('claude-code', 300, 35, at('18:10:00')), rateLimit('codex', 300, 18, at('19:55:00'))],
    quota: [],
    lastSeenAt: at('15:42:27'),
  },
  {
    name: 'win-laptop',
    os: 'Windows 11',
    platform: 'windows',
    online: true,
    local: false,
    priority: 20,
    maxParallel: 2,
    running: 1,
    acceptsNewWork: true,
    pausedReason: null,
    draining: false,
    tunnel: null,
    labels: [],
    resources: [{ name: 'phone', state: 'held', heldBy: 1042, locked: false }],
    commands: true,
    runtimes: [{ runtime: 'codex', installed: true, version: '0.180.0', loggedIn: true, billingMode: 'subscription', models: [], automaticModel: null }],
    rateLimits: [rateLimit('codex', 300, 62, at('21:40:00'))],
    quota: [],
    lastSeenAt: at('15:42:26'),
  },
  {
    name: 'mac-mini',
    os: 'macOS 15',
    platform: 'macos',
    online: true,
    local: false,
    priority: 20,
    maxParallel: 2,
    running: 2,
    acceptsNewWork: true,
    pausedReason: null,
    draining: false,
    tunnel: null,
    labels: [],
    resources: [{ name: 'screen', state: 'held', heldBy: 1055, locked: false }],
    commands: true,
    runtimes: [{ runtime: 'claude-code', installed: true, version: '2.1.357', loggedIn: true, billingMode: 'api', models: [], automaticModel: null }, { runtime: 'codex', installed: true, version: '0.180.0', loggedIn: false, billingMode: null, models: [], automaticModel: null }],
    rateLimits: [rateLimit('claude-code', 300, 81, at('17:30:00'))],
    quota: [],
    lastSeenAt: at('15:42:25'),
  },
  {
    name: 'local',
    os: 'Windows 11',
    platform: 'windows',
    online: true,
    local: true,
    priority: 0,
    maxParallel: 1,
    running: 1,
    acceptsNewWork: true,
    pausedReason: null,
    draining: false,
    tunnel: null,
    labels: [],
    resources: [],
    commands: true,
    runtimes: [{ runtime: 'acp:gemini', installed: true, version: '1.4.0', loggedIn: null, billingMode: null, models: [], automaticModel: null }],
    rateLimits: [rateLimit('acp:gemini', 1_440, 23, at('24:00:00'))],
    quota: [],
    lastSeenAt: at('15:42:28'),
  },
];

export interface DemoData {
  tasks: TaskView[];
  jobs: JobView[];
  nodes: NodeView[];
  /** Steps of each job's only attempt. */
  steps: Map<number, StepView[]>;
}

/** A fresh copy of the demo data; the mock API changes its copy when jobs are stopped. */
export function demoData(): DemoData {
  const jobs = ALL_JOBS.map((demo) => structuredClone(demo.view));
  const tasks = TASKS.map((task): TaskView => {
    const own = jobs.filter((view) => view.task === task.id);
    return { ...task, lastActivityAt: latestChange(own), counts: taskCounts(own) };
  });
  return {
    tasks,
    jobs,
    nodes: structuredClone(NODES),
    steps: new Map(ALL_JOBS.map((demo) => [demo.view.id, structuredClone(demo.steps)])),
  };
}
