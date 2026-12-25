/** Checks of the demo's acceptance run. Fictional, like the rest of the demo data. */
import type {
  Baseline,
  CheckCounts,
  CheckStatus,
  CheckView,
  ContinuesView,
  EvidenceView,
  JobFile,
  JobId,
  JobReport,
  JobView,
  LocalChanges,
  QuestionView,
  TaskId,
  TaskReport,
  TaskView,
} from '../api/types';

interface File { kind: 'image' | 'text'; name: string; description: string; src?: string; size: number }
interface Authored {
  id: string; title: string; status: CheckStatus | null; observation?: string; baseline?: Baseline; at?: string;
  evidence?: File[]; review?: { status: CheckStatus; reason: string; by: string };
}
interface AuthoredReport { commit: string; round: number; continues?: JobId; note?: string; checks: Authored[] }

const page = (view: 'login' | 'home' | 'tabs' | 'error', os: 'win' | 'mac'): string => {
  const body = {
    login: `<rect x="215" y="105" width="210" height="190" rx="10" fill="#fff" stroke="#dee0e3"/><text x="320" y="142" font-size="17" text-anchor="middle" font-weight="600" fill="#1f2329">Sign in to Shop Console</text><rect x="237" y="164" width="166" height="28" rx="5" fill="#f5f6f7" stroke="#dee0e3"/><text x="247" y="182" font-size="11" fill="#8f959e">Work e-mail</text><rect x="237" y="202" width="166" height="28" rx="5" fill="#f5f6f7" stroke="#dee0e3"/><text x="247" y="220" font-size="11" fill="#8f959e">Password</text><rect x="237" y="246" width="166" height="30" rx="5" fill="#1456f0"/><text x="320" y="265" font-size="12" text-anchor="middle" fill="#fff">Sign in</text>`,
    home: `<rect x="0" y="62" width="130" height="338" fill="#fff"/><g fill="#646a73" font-size="12"><text x="20" y="100">Orders</text><text x="20" y="130">Products</text><text x="20" y="160">Customers</text></g><text x="155" y="100" font-size="17" font-weight="600" fill="#1f2329">Good afternoon, Robin</text><g fill="#fff" stroke="#dee0e3"><rect x="155" y="120" width="140" height="70" rx="8"/><rect x="310" y="120" width="140" height="70" rx="8"/><rect x="465" y="120" width="140" height="70" rx="8"/><rect x="155" y="205" width="450" height="160" rx="8"/></g><polyline points="175,335 240,300 305,315 370,262 435,275 500,240 585,228" fill="none" stroke="#1456f0" stroke-width="3"/>`,
    tabs: `<g fill="#fff" stroke="#dee0e3"><rect x="40" y="90" width="270" height="270" rx="8"/><rect x="330" y="90" width="270" height="270" rx="8"/></g><text x="60" y="122" font-size="14" font-weight="600" fill="#1f2329">Tab 1 · Robin</text><text x="350" y="122" font-size="14" font-weight="600" fill="#1f2329">Tab 2 · Robin</text><g fill="#eef1f5"><rect x="60" y="145" width="230" height="16"/><rect x="60" y="175" width="180" height="16"/><rect x="350" y="145" width="230" height="16"/><rect x="350" y="175" width="180" height="16"/></g>`,
    error: `<rect x="170" y="140" width="300" height="110" rx="10" fill="#fff" stroke="#fbbfbc"/><text x="320" y="185" font-size="15" text-anchor="middle" font-weight="600" fill="#ac2f28">Session expired</text><text x="320" y="212" font-size="12" text-anchor="middle" fill="#646a73">refresh_token rejected (401)</text>`,
  }[view];
  const dots = os === 'mac' ? '<circle cx="18" cy="16" r="6" fill="#ff5f57"/><circle cx="38" cy="16" r="6" fill="#febc2e"/><circle cx="58" cy="16" r="6" fill="#28c840"/>' : '<text x="560" y="21" font-size="13" fill="#51565d">—  ☐  ✕</text>';
  return `data:image/svg+xml;utf8,${encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 400" font-family="Segoe UI, sans-serif"><rect width="640" height="400" fill="#f5f6f7"/><rect width="640" height="32" fill="#e4e6ea"/>${dots}<rect y="32" width="640" height="30" fill="#fff"/><rect x="80" y="38" width="420" height="18" rx="9" fill="#eff0f1"/><text x="94" y="51" font-size="10" fill="#646a73">https://console.shop.example</text>${body}</svg>`)}`;
};
const shot = (name: string, description: string, view: Parameters<typeof page>[0], os: 'win' | 'mac' = 'win'): File => ({ kind: 'image', name, description, src: page(view, os), size: 184_000 });
const log = (name: string, description: string): File => ({ kind: 'text', name, description, size: 12_000 });

const T = {
  A1: 'Close the tab and open it again: still signed in',
  A2: 'Restart the client: still signed in',
  A3: 'Sign out in one tab: the other tab signs out too',
  A4: 'Two windows at once: no second sign-in',
  A5: 'Token expires while idle: renewed without a prompt',
  A6: 'Enterprise account: sign-in through SSO',
  A7: 'Client log holds no token in plain text',
};
const ok = (id: keyof typeof T, observation: string, evidence: File[], at: string): Authored => ({ id, title: T[id], status: 'passed', observation, evidence, at });

const REPORTS: Record<number, AuthoredReport> = {
  1051: { commit: '3f2a91c', round: 1, checks: [
    { id: 'A1', title: T.A1, status: 'failed', baseline: 'passed', at: '14:41', observation: 'The sign-in page comes back after reopening the tab. The session cookie is gone: it is set without Max-Age, so closing the last tab drops it.', evidence: [shot('a1-reopened.png', 'After reopening the tab', 'login'), shot('a1-before.png', 'Before closing it', 'home'), log('client.log', 'Client log, 14:39–14:41')] },
    ok('A2', 'Signed in after two restarts.', [shot('a2-restart.png', 'After the second restart', 'home')], '14:44'),
    ok('A3', 'The second tab went to the sign-in page within 2 s.', [shot('a3-tabs.png', 'Both tabs before signing out', 'tabs')], '14:47'),
    ok('A4', 'Both windows show the same user.', [shot('a4-windows.png', 'Two windows', 'tabs')], '14:50'),
    { id: 'A5', title: T.A5, status: 'failed', baseline: 'failed', at: '14:58', observation: 'After 20 minutes idle the client shows "Session expired". 2.7.4 does the same.', evidence: [shot('a5-expired.png', 'After 20 minutes idle', 'error'), shot('a5-274.png', 'The same on 2.7.4', 'error')] },
    { id: 'A6', title: T.A6, status: 'blocked', at: '15:01', observation: 'No enterprise test account on this machine.', evidence: [] },
    { id: 'A7', title: T.A7, status: 'failed', baseline: 'not_compared', at: '15:03', observation: 'The log has a line with "token=".', evidence: [log('client.log', 'The line and its surroundings')], review: { status: 'passed', reason: 'The value is the masked placeholder "token=***"; the script matched the key only.', by: 'Claude Code session' } },
  ] },
  1052: { commit: '3f2a91c', round: 1, checks: [
    { id: 'A1', title: T.A1, status: 'failed', baseline: 'passed', at: '14:43', observation: 'The sign-in page comes back after reopening the tab.', evidence: [shot('a1-reopened.png', 'After reopening the tab', 'login', 'mac')] },
    ok('A2', 'Signed in after a restart.', [shot('a2-restart.png', 'After the restart', 'home', 'mac')], '14:46'),
    ok('A3', 'The second tab signed out within 1 s.', [shot('a3.png', 'Both tabs', 'tabs', 'mac')], '14:49'),
    ok('A4', 'Both windows show the same user.', [shot('a4.png', 'Two windows', 'tabs', 'mac')], '14:51'),
    { id: 'A5', title: T.A5, status: 'failed', baseline: 'failed', at: '15:00', observation: '"Session expired" after 20 minutes idle; 2.7.4 does the same.', evidence: [shot('a5.png', 'After 20 minutes idle', 'error', 'mac')] },
    { id: 'A6', title: T.A6, status: 'blocked', at: '15:02', observation: 'No enterprise test account on this machine.', evidence: [] },
    ok('A7', 'No token in the log.', [log('client.log', 'Whole log')], '15:04'),
  ] },
  1054: { commit: '8b40d77', round: 2, continues: 1051, note: 'Only what had not passed in #1051', checks: [
    ok('A1', 'Still signed in after closing and reopening the tab three times.', [shot('a1-fixed.png', 'After the third time', 'home'), log('client.log', 'Client log')], '15:36'),
    { id: 'A5', title: T.A5, status: null },
    { id: 'A6', title: T.A6, status: null },
  ] },
  1055: { commit: '8b40d77', round: 2, continues: 1052, note: 'Only what had not passed in #1052', checks: [
    ok('A1', 'Still signed in after reopening the tab.', [shot('a1-fixed.png', 'After reopening', 'home', 'mac')], '15:33'),
    { id: 'A5', title: T.A5, status: 'failed', baseline: 'failed', at: '15:35', observation: '"Session expired" after 20 minutes idle, as in 2.7.4.', evidence: [shot('a5.png', 'After 20 minutes idle', 'error', 'mac')] },
    { id: 'A6', title: T.A6, status: null },
  ] },
};

const urls = new Map<string, string>();

/** A made-up digest that stands for a file of the demo. */
function digest(src: string): string {
  let hash = 0xcbf29ce484222325n;
  for (const c of src) hash = ((hash ^ BigInt(c.codePointAt(0) ?? 0)) * 0x100000001b3n) & 0xffffffffffffffffn;
  const id = hash.toString(16).padStart(16, '0').repeat(4);
  urls.set(id, src);
  return id;
}

export const demoFileUrl = (sha256: string): string => urls.get(sha256) ?? 'about:blank';

const at = (clock: string): string => {
  const [h = 0, m = 0] = clock.split(':').map(Number);
  return new Date(2026, 11, 21, h, m).toISOString();
};

const evidence = (file: File): EvidenceView => ({
  name: file.name,
  untrustedDescription: file.description,
  sha256: digest(file.src ?? `data:text/plain;charset=utf-8,${encodeURIComponent(`${file.name}: ${file.description}`)}`),
  size: file.size,
  state: 'available',
  image: file.kind === 'image',
});

const view = (check: Authored): CheckView => ({
  id: check.id,
  title: check.title,
  added: false,
  status: check.status,
  baseline: check.baseline ?? null,
  reportedAt: check.at === undefined ? null : at(check.at),
  reports: check.status === null ? 0 : 1,
  changedFiles: check.status === null ? null : false,
  review: check.review === undefined ? null : { ...check.review, at: at('15:20') },
  evidence: (check.evidence ?? []).map(evidence),
  detailsMissing: false,
  untrustedObservation: check.observation ?? null,
});

/** The counts of a demo job's checks; `null` for a job without checks. */
export function demoCounts(id: JobId, finished: boolean): CheckCounts | null {
  const report = REPORTS[id];
  if (report === undefined) return null;
  const counts: CheckCounts = { total: report.checks.length, reported: 0, passed: 0, failed: 0, failedBefore: 0, blocked: 0, notTested: 0, verdict: null, revision: 1 };
  for (const check of report.checks) {
    const status = check.review?.status ?? check.status;
    if (status === null) continue;
    counts.reported += 1;
    if (status === 'passed') counts.passed += 1;
    else if (status === 'blocked') counts.blocked += 1;
    else if (status === 'not_tested') counts.notTested += 1;
    else if (check.review === undefined && check.baseline === 'failed') counts.failedBefore += 1;
    else counts.failed += 1;
  }
  if (finished) counts.verdict = counts.failed > 0 ? 'failed' : counts.passed + counts.failedBefore < counts.total ? 'blocked' : 'passed';
  return counts;
}

/** The question the agent of a running demo job waits with. */
export function demoQuestion(id: JobId): QuestionView | null {
  if (id !== 1055) return null;
  return {
    question: 1,
    askedAt: at('15:38'),
    expiresAt: at('16:08'),
    untrustedText:
      'Which account should I use for the enterprise sign-in? The SSO page asks for a company domain and I have none.',
    untrustedTried:
      'Looked in the repository’s test accounts and in the client’s saved sign-ins; both hold personal accounts only.',
  };
}

/** The job a demo job goes on from. */
export function demoContinues(id: JobId): ContinuesView | null {
  const job = REPORTS[id]?.continues;
  return job === undefined ? null : { job, newSession: false };
}

/** The second round tests a fix that is not pushed, with a script beside it. */
const LOCAL: LocalChanges = {
  base: '8b40d77', branch: 'fix/sign-in', unpushedCommits: 1,
  changedFiles: ['src/session/cookie.ts', 'src/session/cookie.test.ts'], changedCount: 2,
};
export const demoLocal = (id: JobId): LocalChanges | null => (REPORTS[id]?.round === 2 ? LOCAL : null);
export const demoFiles = (id: JobId): JobFile[] =>
  REPORTS[id]?.round === 2
    ? [{ name: 'expire-session.ps1', sha256: '5d'.repeat(32), size: 1_204, directory: false, executable: false }]
    : [];

export const demoCommit = (id: JobId): string | null => REPORTS[id]?.commit ?? null;

export function demoReport(job: JobView): JobReport {
  const report = REPORTS[job.id];
  return {
    job: job.id,
    task: job.task,
    title: job.title,
    node: job.node,
    commit: demoCommit(job.id),
    local: demoLocal(job.id),
    state: job.state,
    outcome: job.outcome,
    counts: demoCounts(job.id, job.state === 'finished') ?? { total: 0, reported: 0, passed: 0, failed: 0, failedBefore: 0, blocked: 0, notTested: 0, verdict: null, revision: 0 },
    checks: (report?.checks ?? []).map(view),
  };
}

export function demoTaskReport(id: TaskId, tasks: readonly TaskView[], jobs: readonly JobView[]): TaskReport {
  const own = jobs.filter((job) => job.task === id && REPORTS[job.id] !== undefined).sort((a, b) => a.id - b.id);
  return {
    task: id,
    title: tasks.find((task) => task.id === id)?.title ?? null,
    latestCommit: own.map((job) => demoCommit(job.id)).findLast((commit) => commit !== null) ?? null,
    jobs: own.map(demoReport),
  };
}
