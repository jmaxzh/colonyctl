import { useState } from 'react';
import { Banner, Image, ImagePreview, Radio, RadioGroup, Tag } from '@douyinfe/semi-ui-19';
import { IconFile } from '@douyinfe/semi-icons';
import type { BoardApi } from '../api/client';
import type { Baseline, CheckView, EvidenceView, JobReport } from '../api/types';
import { countsText, stateOf } from '../lib/checks';
import { formatBytes, formatClock } from '../lib/format';
import { CHECK_META } from './checkMeta';
import styles from './ChecksCard.module.css';

type FileUrl = BoardApi['fileUrl'];

const BASELINE: Record<Baseline, string> = {
  passed: 'Works in the old version',
  failed: 'Fails in the old version too',
  not_compared: 'Not compared with the old version',
};

const STATE_NOTE = { pending: 'on its way', gone: 'no longer there' } as const;

function Shot({ file, fileUrl }: { file: EvidenceView; fileUrl: FileUrl }) {
  return (
    <figure className={styles.shot}>
      <Image src={fileUrl(file.sha256)} width={136} height={85} alt={file.untrustedDescription} />
      <figcaption title={`${file.untrustedDescription} (${file.name})`}>{file.untrustedDescription}</figcaption>
    </figure>
  );
}

function FileLine({ file, fileUrl }: { file: EvidenceView; fileUrl: FileUrl }) {
  const about = (
    <span>
      {file.untrustedDescription} · {formatBytes(file.size)}
    </span>
  );
  if (file.state !== 'available') {
    return (
      <p className={styles.file}>
        <IconFile size="small" /> {file.name} {about} · {STATE_NOTE[file.state]}
      </p>
    );
  }
  return (
    <a className={styles.file} href={fileUrl(file.sha256)} target="_blank" rel="noreferrer">
      <IconFile size="small" /> {file.name} {about}
    </a>
  );
}

/** One check. What the agent wrote is shown as plain text only. */
function Check({ check, finished, fileUrl }: { check: CheckView; finished: boolean; fileUrl: FileUrl }) {
  const meta = CHECK_META[stateOf(check)];
  const shots = check.evidence.filter((file) => file.image && file.state === 'available');
  const files = check.evidence.filter((file) => !shots.includes(file));
  const missing = check.status === null ? (finished ? 'not reported' : 'not reported yet') : '';
  return (
    <li className={styles.check} data-check={check.id}>
      <span className={styles.icon} style={{ color: meta.ink }} role="img" aria-label={meta.label} title={meta.label}>
        {meta.icon}
      </span>
      <div className={styles.body}>
        <div className={styles.line}>
          <span className={styles.id}>{check.id}</span>
          <span className={styles.title}>{check.title}</span>
          {check.added && <Tag size="small">added</Tag>}
          <span className={styles.at}>{check.reportedAt === null ? missing : formatClock(check.reportedAt)}</span>
        </div>
        {check.untrustedObservation !== null && <p className={styles.observation}>{check.untrustedObservation}</p>}
        {check.detailsMissing && <p className={styles.observation}>The hub does not have the details of this result.</p>}
        {check.status === 'failed' && check.baseline !== null && (
          <Tag size="small" color={check.baseline === 'passed' ? 'red' : 'grey'}>
            {BASELINE[check.baseline]}
          </Tag>
        )}
        {check.review !== null && (
          <p className={styles.review}>
            Changed{check.status === null ? '' : ` from ${CHECK_META[check.status].label}`} to{' '}
            <b>{CHECK_META[check.review.status].label}</b> by {check.review.by}: {check.review.reason}
          </p>
        )}
        {shots.length > 0 && (
          <ImagePreview>
            <div className={styles.shots}>
              {shots.map((file, index) => (
                <Shot key={`${file.sha256}-${index}`} file={file} fileUrl={fileUrl} />
              ))}
            </div>
          </ImagePreview>
        )}
        {files.map((file, index) => (
          <FileLine key={`${file.sha256}-${index}`} file={file} fileUrl={fileUrl} />
        ))}
      </div>
    </li>
  );
}

/** A job's checks, first in the drawer: results, what the agent saw, evidence. */
export function ChecksCard({ report, error, fileUrl }: { report: JobReport | null; error: string | null; fileUrl: FileUrl }) {
  const [open, setOpen] = useState(false);
  const checks = report?.checks ?? [];
  const shown = open ? checks.filter((check) => stateOf(check) !== 'passed') : checks;
  return (
    <section className={styles.card} aria-labelledby="checks-heading">
      <header className={styles.header}>
        <h3 id="checks-heading">Checks</h3>
        <span className={styles.summary}>{report === null ? '' : countsText(report)}</span>
        <RadioGroup
          type="button"
          buttonSize="small"
          value={open ? 'open' : 'all'}
          onChange={(event) => setOpen(event.target.value === 'open')}
          aria-label="Which checks"
        >
          <Radio value="all">All</Radio>
          <Radio value="open">Not passed</Radio>
        </RadioGroup>
      </header>
      {error !== null && (
        <Banner type="danger" fullMode={false} closeIcon={null} description={`Could not load the checks: ${error}`} />
      )}
      <ul className={styles.list}>
        {shown.map((check) => (
          <Check key={check.id} check={check} finished={report?.state === 'finished'} fileUrl={fileUrl} />
        ))}
        {report !== null && shown.length === 0 && <li className={styles.check}>Every check passed.</li>}
      </ul>
    </section>
  );
}
