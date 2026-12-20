import type {
  ConversationDto,
  Direction,
  JobStatus,
  MessageDto,
  MessageStatus,
} from '../bridge/types';

export const PREVIEW_MAX_SCALARS = 24;

/** Collapse all whitespace runs to a single space and trim for one-line previews. */
export function normalizePreviewText(text: string): string {
  return text.replace(/\s+/gu, ' ').trim();
}

/** Truncate by Unicode scalar values so emoji/surrogate pairs are never split. */
export function truncateScalars(text: string, max: number): string {
  const scalars = Array.from(text);
  if (scalars.length <= max) return text;
  return `${scalars.slice(0, max).join('')}…`;
}

export function makePreview(body: string): string {
  return truncateScalars(normalizePreviewText(body), PREVIEW_MAX_SCALARS);
}

export function normalizeSearchText(text: string): string {
  return text.toLocaleLowerCase();
}

/** Literal, case-insensitive (for cased scripts) substring check. No wildcards. */
export function literalIncludes(haystack: string, needle: string): boolean {
  if (!needle) return true;
  return normalizeSearchText(haystack).includes(normalizeSearchText(needle));
}

/**
 * Compare peers in Unicode code-point order. This matches Rust's UTF-8 string
 * ordering for the ASCII phone keys in practice and avoids locale-dependent
 * collation so list order stays stable across machines.
 */
export function comparePeerAsc(a: string, b: string): number {
  if (a === b) return 0;
  const left = Array.from(a);
  const right = Array.from(b);
  const length = Math.min(left.length, right.length);
  for (let i = 0; i < length; i += 1) {
    const l = left[i].codePointAt(0) ?? 0;
    const r = right[i].codePointAt(0) ?? 0;
    if (l !== r) return l < r ? -1 : 1;
  }
  return left.length - right.length;
}

function timestampMs(value: string | null | undefined): number {
  if (!value) return Number.NaN;
  return Date.parse(value);
}

/** Stable order required by architecture §7.4: lastMessageAt DESC, peer ASC. */
export function compareConversations(a: ConversationDto, b: ConversationDto): number {
  const aMs = timestampMs(a.lastMessageAt);
  const bMs = timestampMs(b.lastMessageAt);
  const aValid = Number.isFinite(aMs);
  const bValid = Number.isFinite(bMs);
  if (aValid && bValid && aMs !== bMs) return bMs - aMs;
  if (aValid !== bValid) return aValid ? -1 : 1;
  return comparePeerAsc(a.peer, b.peer);
}

export function sortConversations(conversations: readonly ConversationDto[]): ConversationDto[] {
  return [...conversations].sort(compareConversations);
}

export function compareSeqAsc(a: string, b: string): number {
  try {
    const left = BigInt(a);
    const right = BigInt(b);
    return left < right ? -1 : left > right ? 1 : 0;
  } catch {
    return comparePeerAsc(a, b);
  }
}

/** Ascending stable message order: seq first, then timestamps, then id. */
export function compareMessages(a: MessageDto, b: MessageDto): number {
  const bySeq = compareSeqAsc(a.seq, b.seq);
  if (bySeq !== 0) return bySeq;
  const aMs = timestampMs(a.occurredAt);
  const bMs = timestampMs(b.occurredAt);
  if (Number.isFinite(aMs) && Number.isFinite(bMs) && aMs !== bMs) return aMs - bMs;
  const aRecv = timestampMs(a.receivedAt);
  const bRecv = timestampMs(b.receivedAt);
  if (Number.isFinite(aRecv) && Number.isFinite(bRecv) && aRecv !== bRecv) {
    return aRecv - bRecv;
  }
  return comparePeerAsc(a.id, b.id);
}

/** Merge by public id while keeping every distinct message, then sort stably. */
export function mergeMessages(
  existing: readonly MessageDto[],
  incoming: readonly MessageDto[],
): MessageDto[] {
  const byId = new Map<string, MessageDto>();
  for (const message of existing) byId.set(message.id, message);
  for (const message of incoming) byId.set(message.id, message);
  return Array.from(byId.values()).sort(compareMessages);
}

export const AVATAR_COLORS = [
  '#e04f5f',
  '#dd7a32',
  '#c79a2b',
  '#2f9e74',
  '#2b8fa8',
  '#4169e1',
  '#7c5ce0',
  '#c14a9a',
] as const;

/** Legacy avatar label: last two digits of the peer, otherwise 「信」. */
export function avatarInitial(peer: string): string {
  const digits = peer.replace(/\D/gu, '');
  return digits.length >= 2 ? digits.slice(-2) : '信';
}

/** Legacy palette rule: fold UTF-16 code units as hash*31+char (mod 9973) then 8 colors. */
export function avatarColor(peer: string): string {
  let hash = 0;
  for (let i = 0; i < peer.length; i += 1) {
    hash = (hash * 31 + peer.charCodeAt(i)) % 9973;
  }
  return AVATAR_COLORS[hash % AVATAR_COLORS.length];
}

function pad2(value: number): string {
  return String(value).padStart(2, '0');
}

function toDate(value: string | number | Date): Date {
  return value instanceof Date ? value : new Date(value);
}

function isValidDate(date: Date): boolean {
  return Number.isFinite(date.getTime());
}

function isSameLocalDay(a: Date, b: Date): boolean {
  return (
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate()
  );
}

export function formatLocalDateKey(value: string | number | Date): string {
  const date = toDate(value);
  if (!isValidDate(date)) return 'invalid';
  return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;
}

export function formatClock(value: string | number | Date): string {
  const date = toDate(value);
  if (!isValidDate(date)) return '--:--';
  return `${pad2(date.getHours())}:${pad2(date.getMinutes())}`;
}

/** Conversation list time: today HH:mm, otherwise MM-dd HH:mm. */
export function formatListTime(value: string | number | Date, nowMs: number): string {
  const date = toDate(value);
  if (!isValidDate(date)) return '--';
  const now = new Date(nowMs);
  if (isSameLocalDay(date, now)) return formatClock(date);
  return `${pad2(date.getMonth() + 1)}-${pad2(date.getDate())} ${formatClock(date)}`;
}

export function formatMessageTime(value: string | number | Date): string {
  return formatClock(value);
}

/** Full local timestamp for copy/export-like text and tooltips. */
export function formatDateTime(value: string | number | Date): string {
  const date = toDate(value);
  if (!isValidDate(date)) return '未知时间';
  return `${formatLocalDateKey(date)} ${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`;
}

/** Local date separator label: 今天 / 昨天 / yyyy-MM-dd. */
export function formatDateHeader(value: string | number | Date, nowMs: number): string {
  const date = toDate(value);
  if (!isValidDate(date)) return '未知日期';
  const now = new Date(nowMs);
  if (isSameLocalDay(date, now)) return '今天';
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1);
  if (isSameLocalDay(date, yesterday)) return '昨天';
  return formatLocalDateKey(date);
}

export const MESSAGE_STATUS_LABEL: Record<MessageStatus, string> = {
  received: '已接收',
  queued: '待发送',
  in_flight: '正在发送…',
  device_accepted: '模组已接受任务（尚未确认短信中心）',
  submitted: '短信中心已接受（等待送达报告）',
  delivered: '已送达（运营商回执）',
  partial_failed: '部分已发 / 部分失败',
  failed: '发送失败',
  unknown: '结果未知，请先核对手机/账单再决定是否重发',
};

export const JOB_STATUS_LABEL: Record<JobStatus, string> = {
  queued: '待发送',
  in_flight: '正在发送…',
  device_accepted: '模组已接受任务（尚未确认短信中心）',
  submitted: '短信中心已接受（等待送达报告）',
  delivered: '已送达（运营商回执）',
  partial_failed: '部分已发 / 部分失败',
  failed: '发送失败',
  unknown: '结果未知，请先核对手机/账单再决定是否重发',
};

export function messageStatusLabel(message: Pick<MessageDto, 'direction' | 'status'>): string {
  if (message.direction === 'in') return '已接收';
  return MESSAGE_STATUS_LABEL[message.status] ?? '状态未知';
}

export function directionLabel(direction: Direction): string {
  return direction === 'out' ? '发出' : '收到';
}

/**
 * Plain-text "copy whole conversation". Bodies stay verbatim (including line
 * breaks); each entry carries full local time and direction, never a fake
 * delivery claim or an already-decorated bubble arrow.
 */
export function formatConversationForClipboard(messages: readonly MessageDto[]): string {
  return messages
    .map(
      (message) =>
        `[${formatDateTime(message.occurredAt)}] ${directionLabel(message.direction)}\n${message.body}\n`,
    )
    .join('\n');
}

/** Count Unicode scalar values (not UTF-16 code units) for the send limit. */
export function countUnicodeScalars(text: string): number {
  return Array.from(text).length;
}

export function formatUnreadBadge(count: number): string {
  if (count <= 0) return '';
  return count > 99 ? '99+' : String(count);
}

export function truncateId(value: string, keep = 8): string {
  if (value.length <= keep) return value;
  return `${value.slice(0, keep)}…`;
}
