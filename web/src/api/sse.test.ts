import { describe, expect, it } from 'vitest';
import { parseBoardEvent, SseParser } from './sse';
import { queryString } from './client';
import { parseJobId, readUrlParams } from '../hooks/useUrlParams';

describe('SseParser', () => {
  it('parses events split across chunks, with CRLF, comments and multi-line data', () => {
    const parser = new SseParser();
    expect(parser.push(': keep-alive\r\n\r\nid: 7\r\nevent: counts\r\nda')).toEqual([]);
    expect(parser.push('ta: {"a":\r')).toEqual([]);
    const messages = parser.push('\ndata: 1}\r\n\r\nevent: job\ndata: x\n\n');
    expect(messages).toEqual([
      { event: 'counts', data: '{"a":\n1}', id: '7' },
      { event: 'job', data: 'x', id: '7' },
    ]);
  });

  it('does not dispatch messages without data and defaults the event name', () => {
    const parser = new SseParser();
    expect(parser.push('event: job\n\ndata: y\n\n')).toEqual([{ event: 'message', data: 'y', id: null }]);
  });
});

describe('parseBoardEvent', () => {
  const counts = { running: 1, quiet: 0, queued: 2, failedToday: 0 };

  it('reads the tagged object and wraps an untagged one by event name', () => {
    expect(parseBoardEvent({ event: 'counts', data: JSON.stringify({ type: 'counts', counts }), id: '1' })).toEqual({
      type: 'counts',
      counts,
    });
    expect(parseBoardEvent({ event: 'counts', data: JSON.stringify(counts), id: '1' })).toEqual({ type: 'counts', counts });
  });

  it('ignores unknown types and unreadable data', () => {
    expect(parseBoardEvent({ event: 'later', data: '{"type":"later"}', id: null })).toBeNull();
    expect(parseBoardEvent({ event: 'job', data: 'not json', id: null })).toBeNull();
  });
});

describe('links and queries', () => {
  it('reads ?job=, ?task= and the legacy ?s=', () => {
    expect(readUrlParams('?job=%231042&task=claude-code%3Aabc&theme=dark')).toEqual({
      job: 1042,
      task: 'claude-code:abc',
      session: null,
    });
    expect(readUrlParams('?s=sess-1')).toEqual({ job: null, task: null, session: 'sess-1' });
    expect(parseJobId('12x')).toBeNull();
    expect(parseJobId('')).toBeNull();
  });

  it('leaves out empty query values', () => {
    expect(queryString({ task: 'a b', before: null, limit: 20, state: undefined })).toBe('?task=a+b&limit=20');
    expect(queryString({ job: null })).toBe('');
  });
});
