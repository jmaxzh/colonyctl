import type { MouseEvent } from 'react';
import { Banner, SideSheet, Spin } from '@douyinfe/semi-ui-19';
import type { BoardApi } from '../api/client';
import type { JobId, JobView, TaskView } from '../api/types';
import { useLoaded } from '../hooks/useReport';
import { roundRows, stateOf, versionText } from '../lib/checks';
import { jobHref } from '../lib/url';
import { CHECK_META } from './checkMeta';
import { NodeLabel } from './NodeLabel';
import styles from './RoundsSheet.module.css';

interface RoundsSheetProps {
  api: BoardApi;
  visible: boolean;
  /** The task; stays set while the sheet animates closed. */
  task: TaskView | null;
  /** The task's jobs on the board: a change of their checks fetches the report again. */
  jobs: readonly JobView[];
  onClose: () => void;
  onOpenJob: (id: JobId) => void;
}

/** Every check of a task in every round and on every machine. */
export default function RoundsSheet({ api, visible, task, jobs, onClose, onOpenJob }: RoundsSheetProps) {
  const revision = jobs.map((job) => `${job.id}:${job.state}:${job.checks?.revision ?? ''}`).join();
  const id = task?.id ?? null;
  const { value: report, error } = useLoaded(id, visible && id !== null ? `${id} ${revision}` : null, () => api.getTaskReport(id ?? ''));
  const rows = report === null ? [] : roundRows(report);
  const open = (event: MouseEvent, job: JobId) => {
    event.preventDefault();
    onClose();
    onOpenJob(job);
  };
  const old = (commit: string | null) => (commit !== null && commit !== report?.latestCommit ? styles.old : undefined);
  return (
    <SideSheet
      visible={visible && task !== null}
      onCancel={onClose}
      closeOnEsc
      width="min(980px, 100%)"
      bodyStyle={{ padding: '0 24px 24px' }}
      title={
        <span className={styles.heading}>
          {task?.title ?? task?.id}
          {report !== null && (
            <small>
              {rows.length} checks · {report.jobs.length} jobs
            </small>
          )}
        </span>
      }
    >
      {error !== null && <Banner type="danger" fullMode={false} closeIcon={null} description={`Could not load the checks: ${error}`} />}
      {report === null && error === null && <Spin />}
      {report !== null && (
        <div className={styles.scroll}>
          <table className={styles.table}>
            <thead>
              <tr>
                <th scope="col">Check</th>
                {report.jobs.map((job) => (
                  <th key={job.job} scope="col" className={old(job.commit)}>
                    <a href={jobHref(job.job)} onClick={(event) => open(event, job.job)} title={job.title}>
                      #{job.job}
                    </a>
                    <br />
                    <NodeLabel name={job.node} />
                    <br />
                    {job.commit === null ? '—' : <code title={job.commit}>{versionText(job.commit, job.local)}</code>}
                    {old(job.commit) !== undefined && ' · older'}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => (
                <tr key={JSON.stringify([row.id, row.title])}>
                  <th scope="row">
                    <b>{row.id}</b> {row.title}
                  </th>
                  {row.cells.map((check, column) => {
                    const job = report.jobs[column];
                    if (job === undefined) return null;
                    if (check === null) {
                      return (
                        <td key={job.job} className={`${old(job.commit) ?? ''} ${styles.none}`}>
                          not in this round
                        </td>
                      );
                    }
                    const meta = CHECK_META[stateOf(check)];
                    return (
                      <td key={job.job} className={old(job.commit)} title={check.untrustedObservation ?? undefined}>
                        <span className={styles.mark} style={{ color: meta.ink }} aria-hidden>
                          {meta.icon}
                        </span>
                        {meta.label}
                        {check.review !== null && <small> · changed</small>}
                      </td>
                    );
                  })}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </SideSheet>
  );
}
