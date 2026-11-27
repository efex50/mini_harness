import type { ExecOutputSegment, WorkerExecStreamKind } from '@/types/api';

const utf8Encoder = new TextEncoder();

/** Returns the UTF-8 byte length of `text`. */
export function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).length;
}

export interface ExecOutputBuffer {
  segments: ExecOutputSegment[];
  retainedBytes: number;
  truncated: boolean;
}

/**
 * Appends decoded output or a gap marker to a bounded segment buffer,
 * trimming oldest text when `retainedBytes` exceeds `maxBytes`.
 */
export function appendExecOutputSegment(
  target: ExecOutputBuffer,
  stream: WorkerExecStreamKind | 'gap',
  text: string,
  maxBytes: number,
  byteCount?: number
): void {
  if (!text) return;
  const bytes = byteCount ?? utf8ByteLength(text);
  const last = target.segments[target.segments.length - 1];
  if (last && last.stream === stream && stream !== 'gap') {
    last.text += text;
    last.bytes += bytes;
  } else {
    target.segments.push({ stream, text, bytes });
  }
  target.retainedBytes += bytes;

  while (target.retainedBytes > maxBytes && target.segments.length > 0) {
    const first = target.segments[0];
    if (!first) break;
    const excess = target.retainedBytes - maxBytes;
    if (first.bytes <= excess) {
      target.segments.shift();
      target.retainedBytes -= first.bytes;
      target.truncated = true;
    } else {
      const ratio = excess / first.bytes;
      let cutChars = Math.max(1, Math.ceil(first.text.length * ratio));
      if (cutChars < first.text.length) {
        const code = first.text.charCodeAt(cutChars - 1);
        if (code >= 0xd800 && code <= 0xdbff) {
          cutChars += 1;
        }
      }
      first.text = first.text.slice(cutChars);
      const remainingBytes = utf8ByteLength(first.text);
      target.retainedBytes -= first.bytes - remainingBytes;
      first.bytes = remainingBytes;
      target.truncated = true;
      if (first.text.length === 0) {
        target.segments.shift();
      }
    }
  }
}

/**
 * Manages stateful streaming UTF-8 `TextDecoder` instances per stream key so
 * multi-byte characters split across base64 SSE chunks decode cleanly.
 */
export class ExecDecoderPool {
  private readonly decoders = new Map<string, TextDecoder>();

  decode(key: string, b64: string): { text: string; byteLength: number; rawBytes: number } {
    if (!b64) return { text: '', byteLength: 0, rawBytes: 0 };
    let decoder = this.decoders.get(key);
    if (!decoder) {
      decoder = new TextDecoder('utf-8');
      this.decoders.set(key, decoder);
    }
    try {
      const binary = atob(b64);
      const bytes = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i += 1) {
        bytes[i] = binary.charCodeAt(i);
      }
      const text = decoder.decode(bytes, { stream: true });
      return { text, byteLength: utf8ByteLength(text), rawBytes: bytes.length };
    } catch {
      return { text: '', byteLength: 0, rawBytes: 0 };
    }
  }

  flush(key: string): string {
    const decoder = this.decoders.get(key);
    if (!decoder) return '';
    this.decoders.delete(key);
    return decoder.decode(new Uint8Array(0), { stream: false });
  }

  delete(key: string): void {
    this.decoders.delete(key);
  }

  clear(): void {
    this.decoders.clear();
  }
}
