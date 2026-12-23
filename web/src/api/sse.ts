import type { BoardEvent } from './types';

/** One server-sent event as the stream delivers it. */
export interface SseMessage {
  /** The `event` field; `message` when absent. */
  event: string;
  data: string;
  /** The `id` field, if the message had one. */
  id: string | null;
}

/**
 * Incremental parser for `text/event-stream` (the WHATWG event stream format): feed it
 * decoded text as it arrives and it returns the complete messages. Comments (the hub's
 * keep-alives) and `retry` fields are dropped; messages without data are not dispatched.
 */
export class SseParser {
  private buffer = '';
  private event = '';
  private data: string[] = [];
  private id: string | null = null;
  private sawCarriageReturn = false;

  push(chunk: string): SseMessage[] {
    let text = chunk;
    // A CRLF pair split across chunks: the LF belongs to the line the CR already ended.
    if (this.sawCarriageReturn && text.startsWith('\n')) text = text.slice(1);
    this.sawCarriageReturn = text.endsWith('\r');
    this.buffer += text;

    const messages: SseMessage[] = [];
    const lineBreak = /\r\n|\r|\n/g;
    let start = 0;
    let match: RegExpExecArray | null;
    while ((match = lineBreak.exec(this.buffer)) !== null) {
      const line = this.buffer.slice(start, match.index);
      start = match.index + match[0].length;
      const message = this.line(line);
      if (message !== null) messages.push(message);
    }
    this.buffer = this.buffer.slice(start);
    return messages;
  }

  private line(line: string): SseMessage | null {
    if (line === '') return this.dispatch();
    if (line.startsWith(':')) return null;
    const colon = line.indexOf(':');
    const field = colon === -1 ? line : line.slice(0, colon);
    let value = colon === -1 ? '' : line.slice(colon + 1);
    if (value.startsWith(' ')) value = value.slice(1);
    switch (field) {
      case 'event':
        this.event = value;
        break;
      case 'data':
        this.data.push(value);
        break;
      case 'id':
        if (!value.includes('\0')) this.id = value;
        break;
      default:
        // `retry` and unknown fields are ignored.
        break;
    }
    return null;
  }

  private dispatch(): SseMessage | null {
    const message =
      this.data.length === 0 ? null : { event: this.event || 'message', data: this.data.join('\n'), id: this.id };
    this.event = '';
    this.data = [];
    return message;
  }
}

const EVENT_TYPES: ReadonlySet<string> = new Set(['snapshot', 'job', 'task', 'node', 'step', 'counts']);

/**
 * A `BoardEvent` from one SSE message (api.md §5). `data` is the tagged JSON object; a
 * payload without the `type` tag is wrapped using the SSE `event` name. Types this board
 * does not know and unreadable data give `null`, so newer hubs do not break older boards.
 */
export function parseBoardEvent(message: SseMessage): BoardEvent | null {
  let value: unknown;
  try {
    value = JSON.parse(message.data);
  } catch {
    return null;
  }
  if (typeof value !== 'object' || value === null) return null;
  const tagged = value as { type?: unknown };
  if (typeof tagged.type === 'string') {
    return EVENT_TYPES.has(tagged.type) ? (value as BoardEvent) : null;
  }
  if (!EVENT_TYPES.has(message.event)) return null;
  return { type: message.event, [message.event]: value } as unknown as BoardEvent;
}
