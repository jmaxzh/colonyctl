/**
 * Demo snapshot for the design mock. Everything here is fictional: the app
 * ("shop"), repositories, devices and sessions are made up.
 *
 * The board clock starts at `DEMO_NOW` and then advances in real time, so
 * running jobs keep ticking while the page is open.
 */
import type { AgentRef, BoardSnapshot, Job, Step, Usage } from '../types';

/**
 * `at('15:15:02')` → ISO timestamp for that wall-clock time on the demo day,
 * in the viewer's timezone, so the mock reads the same everywhere.
 * Hours past 23 roll over to the next day.
 */
function at(hms: string): string {
  const [h = 0, m = 0, s = 0] = hms.split(':').map(Number);
  return new Date(2026, 11, 21, h, m, s).toISOString();
}

export const DEMO_NOW = at('15:42:30');

const androidTester: AgentRef = {
  name: 'android-tester',
  runtime: 'codex',
  model: 'gpt-6.2-sol',
  effort: 'medium',
};

const webReviewer: AgentRef = {
  name: 'web-reviewer',
  runtime: 'claude-code',
  model: 'opus',
  effort: null,
};

const geminiDocs: AgentRef = {
  name: 'gemini-docs',
  runtime: 'acp:gemini',
  model: null,
  effort: null,
};

const usage = (
  agent: AgentRef,
  inputTokens: number,
  cachedInputTokens: number,
  outputTokens: number,
  reasoningTokens: number,
  estCostUsd: number | null,
): Usage => ({
  inputTokens,
  cachedInputTokens,
  outputTokens,
  reasoningTokens,
  estCostUsd,
  model: agent.model,
  effort: agent.effort,
});

type StepInput = Step extends infer S ? (S extends Step ? Omit<S, 'id'> : never) : never;

const steps = (jobId: number, list: StepInput[]): Step[] =>
  list.map((step, index) => ({ ...step, id: `${jobId}-${index + 1}` }) as Step);

// ---------------------------------------------------------------------------
// Task 1: Checkout flow regression on Android
// ---------------------------------------------------------------------------

const job1041: Job = {
  id: 1041,
  taskId: 'task-checkout',
  title: 'Run checkout E2E on Android 15 emulator',
  status: 'failed',
  verdict: 'failed',
  agent: androidTester,
  node: 'win-desktop',
  createdAt: at('14:59:02'),
  startedAt: at('14:59:10'),
  finishedAt: at('15:13:48'),
  lastEventAt: at('15:13:48'),
  worktree: 'C:\\colony\\wt\\shop-app\\job-1041',
  waitingFor: null,
  usage: usage(androidTester, 612_400, 480_100, 18_700, 9_100, 0.94),
  conclusion: `## Checkout crashes after applying a coupon

\`CouponCheckoutTest.applyCouponThenPay\` fails on the Android 15 emulator with a \`NullPointerException\` in \`CartSummaryView.renderTotals\` when the coupon has no discount amount.

- Reproduced in 3 of 3 runs.
- Not reproducible on 2.7.4.
- Suggested next step: bisect on a physical phone.`,
  stoppedBy: null,
  steps: steps(1041, [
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
  ]),
};

const job1042: Job = {
  id: 1042,
  taskId: 'task-checkout',
  title: 'Bisect coupon crash on physical phone',
  status: 'running',
  verdict: null,
  agent: androidTester,
  node: 'win-laptop',
  createdAt: at('15:14:30'),
  startedAt: at('15:15:02'),
  finishedAt: null,
  lastEventAt: at('15:42:21'),
  worktree: 'C:\\colony\\wt\\shop-app\\job-1042',
  waitingFor: null,
  usage: usage(androidTester, 1_486_200, 1_204_800, 48_900, 21_300, 2.41),
  conclusion: null,
  stoppedBy: null,
  steps: steps(1042, [
    { kind: 'lifecycle', at: at('15:15:02'), text: 'Started on win-laptop · lock acquired: phone' },
    { kind: 'lifecycle', at: at('15:15:04'), text: 'Worktree ready at C:\\colony\\wt\\shop-app\\job-1042 (2.8.0-rc1)' },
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
      usage: usage(androidTester, 1_311_000, 1_120_400, 42_600, 18_900, 2.12),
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
  ]),
};

const job1043: Job = {
  id: 1043,
  taskId: 'task-checkout',
  title: 'Verify coupon fix on physical phone',
  status: 'queued',
  verdict: null,
  agent: androidTester,
  node: 'win-laptop',
  createdAt: at('15:31:12'),
  startedAt: null,
  finishedAt: null,
  lastEventAt: at('15:31:12'),
  worktree: null,
  waitingFor: { resource: 'phone', node: 'win-laptop', heldBy: 1042 },
  usage: null,
  conclusion: null,
  stoppedBy: null,
  steps: steps(1043, [
    { kind: 'lifecycle', at: at('15:31:12'), text: 'Queued by the orchestrator' },
    { kind: 'lifecycle', at: at('15:31:12'), text: 'Waiting for phone on win-laptop (held by #1042)' },
  ]),
};

// ---------------------------------------------------------------------------
// Task 2: Release 2.8 smoke test across platforms
// ---------------------------------------------------------------------------

const job1036: Job = {
  id: 1036,
  taskId: 'task-release',
  title: 'Smoke test web checkout in Chromium and Firefox',
  status: 'passed',
  verdict: 'passed',
  agent: webReviewer,
  node: 'win-desktop',
  createdAt: at('14:21:40'),
  startedAt: at('14:22:01'),
  finishedAt: at('14:49:02'),
  lastEventAt: at('14:49:02'),
  worktree: 'C:\\colony\\wt\\shop-web\\job-1036',
  waitingFor: null,
  usage: usage(webReviewer, 2_104_500, 1_876_000, 61_200, 14_800, 4.87),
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
  stoppedBy: null,
  steps: steps(1036, [
    { kind: 'lifecycle', at: at('14:22:01'), text: 'Started on win-desktop' },
    { kind: 'lifecycle', at: at('14:22:03'), text: 'Worktree ready at C:\\colony\\wt\\shop-web\\job-1036 (release/2.8)' },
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
      usage: usage(webReviewer, 1_920_000, 1_710_300, 52_400, 12_100, 4.31),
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
      output: `[colony/job-1036 7e21c90] test(e2e): add 2.8 checkout smoke suite
 1 file changed, 65 insertions(+)`,
    },
    {
      kind: 'message',
      at: at('14:48:40'),
      markdown: 'All scenarios pass on both engines. Writing the conclusion.',
    },
    { kind: 'lifecycle', at: at('14:49:02'), text: 'Finished · verdict passed · worktree kept' },
  ]),
};

const job1037: Job = {
  id: 1037,
  taskId: 'task-release',
  title: 'Smoke test web checkout in Safari',
  status: 'running',
  verdict: null,
  agent: webReviewer,
  node: 'mac-mini',
  createdAt: at('14:21:40'),
  startedAt: at('15:18:30'),
  finishedAt: null,
  lastEventAt: at('15:28:10'),
  worktree: '/Users/colony/wt/shop-web/job-1037',
  waitingFor: null,
  usage: usage(webReviewer, 903_300, 760_000, 22_400, 6_000, 2.1),
  conclusion: null,
  stoppedBy: null,
  steps: steps(1037, [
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
  ]),
};

const job1038: Job = {
  id: 1038,
  taskId: 'task-release',
  title: 'Smoke test Android release build',
  status: 'passed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-laptop',
  createdAt: at('14:21:40'),
  startedAt: at('14:24:05'),
  finishedAt: at('14:58:11'),
  lastEventAt: at('14:58:11'),
  worktree: 'C:\\colony\\wt\\shop-app\\job-1038',
  waitingFor: null,
  usage: usage(androidTester, 744_000, 598_000, 25_300, 11_800, 1.12),
  conclusion: `## Android 2.8.0-rc1 release build: smoke test passed

18 of 18 smoke tests passed on the phone. Cold start 1.4 s (2.7.4: 1.5 s). No new warnings in logcat.`,
  stoppedBy: null,
  steps: steps(1038, [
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
  ]),
};

// ---------------------------------------------------------------------------
// Task 3: Flaky login test investigation
// ---------------------------------------------------------------------------

const job1031: Job = {
  id: 1031,
  taskId: 'task-login',
  title: 'Run LoginTest 50 times and collect failures',
  status: 'passed',
  verdict: 'passed',
  agent: androidTester,
  node: 'win-desktop',
  createdAt: at('11:06:10'),
  startedAt: at('11:06:30'),
  finishedAt: at('11:41:15'),
  lastEventAt: at('11:41:15'),
  worktree: 'C:\\colony\\wt\\shop-app\\job-1031',
  waitingFor: null,
  usage: usage(androidTester, 1_102_000, 950_000, 31_800, 15_500, 1.63),
  conclusion: `## LoginTest fails 3 times in 50 runs

All 3 failures time out in \`awaitTokenRefresh()\` while a refresh started by the splash screen is still in flight. Likely a race between the two refresh calls.`,
  stoppedBy: null,
  steps: steps(1031, [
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
  ]),
};

const job1032: Job = {
  id: 1032,
  taskId: 'task-login',
  title: 'Draft fix for token refresh race',
  status: 'stopped',
  verdict: null,
  agent: webReviewer,
  node: 'win-desktop',
  createdAt: at('11:42:00'),
  startedAt: at('11:42:20'),
  finishedAt: at('12:02:05'),
  lastEventAt: at('12:02:05'),
  worktree: 'C:\\colony\\wt\\shop-app\\job-1032',
  waitingFor: null,
  usage: usage(webReviewer, 214_600, 160_000, 7_900, 1_200, 0.71),
  conclusion: null,
  stoppedBy: 'you',
  steps: steps(1032, [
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
  ]),
};

const job1033: Job = {
  id: 1033,
  taskId: 'task-login',
  title: 'Review retry patch for LoginTest',
  status: 'blocked',
  verdict: 'blocked',
  agent: webReviewer,
  node: 'local',
  createdAt: at('12:04:30'),
  startedAt: at('12:05:00'),
  finishedAt: at('12:19:40'),
  lastEventAt: at('12:19:40'),
  worktree: 'C:\\colony\\wt\\shop-app\\job-1033',
  waitingFor: null,
  usage: usage(webReviewer, 96_300, 60_200, 3_100, 400, 0.32),
  conclusion: `## Blocked: patch branch is not on the remote

\`fix/login-retry\` does not exist on \`origin\`, so there is nothing to review. Push the branch (or attach the patch) and rerun this job.`,
  stoppedBy: null,
  steps: steps(1033, [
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
  ]),
};

// ---------------------------------------------------------------------------
// Task 4: Docs site link audit
// ---------------------------------------------------------------------------

const job1046: Job = {
  id: 1046,
  taskId: 'task-docs',
  title: 'Crawl docs site and list broken links',
  status: 'passed',
  verdict: 'passed',
  agent: geminiDocs,
  node: 'local',
  createdAt: at('15:20:30'),
  startedAt: at('15:20:41'),
  finishedAt: at('15:33:02'),
  lastEventAt: at('15:33:02'),
  worktree: 'C:\\colony\\wt\\docs-site\\job-1046',
  waitingFor: null,
  usage: usage(geminiDocs, 388_000, 0, 12_600, 0, null),
  conclusion: `## Found 7 broken links on 4 pages

| Page | Broken links |
| --- | --- |
| \`guide/install.md\` | 2 |
| \`guide/upgrade.md\` | 1 |
| \`reference/cli.md\` | 3 |
| \`faq.md\` | 1 |`,
  stoppedBy: null,
  steps: steps(1046, [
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
  ]),
};

const job1047: Job = {
  id: 1047,
  taskId: 'task-docs',
  title: 'Fix the 7 broken links in docs',
  status: 'running',
  verdict: null,
  agent: geminiDocs,
  node: 'local',
  createdAt: at('15:33:20'),
  startedAt: at('15:34:02'),
  finishedAt: null,
  lastEventAt: at('15:41:52'),
  worktree: 'C:\\colony\\wt\\docs-site\\job-1047',
  waitingFor: null,
  usage: usage(geminiDocs, 126_400, 0, 4_100, 0, null),
  conclusion: null,
  stoppedBy: null,
  steps: steps(1047, [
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
  ]),
};

export const demoSnapshot: BoardSnapshot = {
  generatedAt: at('15:42:28'),
  tasks: [
    {
      id: 'task-checkout',
      title: 'Checkout flow regression on Android',
      orchestrator: { kind: 'claude-code', label: 'Claude Code session', sessionId: 'sess-7f3a21' },
      startedAt: at('14:58:40'),
    },
    {
      id: 'task-release',
      title: 'Release 2.8 smoke test across platforms',
      orchestrator: { kind: 'claude-code', label: 'Claude Code session', sessionId: 'sess-52c0e9' },
      startedAt: at('14:20:12'),
    },
    {
      id: 'task-login',
      title: 'Flaky login test investigation',
      orchestrator: { kind: 'claude-code', label: 'Claude Code session', sessionId: 'sess-19bd44' },
      startedAt: at('11:05:30'),
    },
    {
      id: 'task-docs',
      title: 'Docs site link audit',
      orchestrator: { kind: 'claude-code', label: 'Claude Code session', sessionId: 'sess-c8e170' },
      startedAt: at('15:20:05'),
    },
  ],
  jobs: [job1041, job1042, job1043, job1036, job1037, job1038, job1031, job1032, job1033, job1046, job1047],
  nodes: [
    {
      name: 'win-desktop',
      os: 'Windows 11',
      online: true,
      isLocal: false,
      priority: 30,
      maxParallel: 3,
      lastSeenAt: at('15:42:27'),
      resources: [{ name: 'emulator', heldBy: null }],
      rateLimits: [
        { provider: 'Claude', window: '5h', usedPercent: 35, resetsAt: at('18:10:00') },
        { provider: 'Codex', window: '5h', usedPercent: 18, resetsAt: at('19:55:00') },
      ],
    },
    {
      name: 'win-laptop',
      os: 'Windows 11',
      online: true,
      isLocal: false,
      priority: 20,
      maxParallel: 2,
      lastSeenAt: at('15:42:26'),
      resources: [{ name: 'phone', heldBy: 1042 }],
      rateLimits: [{ provider: 'Codex', window: '5h', usedPercent: 62, resetsAt: at('21:40:00') }],
    },
    {
      name: 'mac-mini',
      os: 'macOS 15',
      online: true,
      isLocal: false,
      priority: 20,
      maxParallel: 2,
      lastSeenAt: at('15:42:25'),
      resources: [{ name: 'screen', heldBy: 1037 }],
      rateLimits: [{ provider: 'Claude', window: '5h', usedPercent: 81, resetsAt: at('17:30:00') }],
    },
    {
      name: 'local',
      os: 'Windows 11',
      online: true,
      isLocal: true,
      priority: 0,
      maxParallel: 1,
      lastSeenAt: at('15:42:28'),
      resources: [],
      rateLimits: [{ provider: 'Gemini', window: 'daily', usedPercent: 23, resetsAt: at('24:00:00') }],
    },
  ],
};
