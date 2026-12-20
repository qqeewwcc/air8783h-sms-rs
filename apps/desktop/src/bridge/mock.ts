import type {
  AppSnapshot,
  Bridge,
  Capabilities,
  ClipboardPort,
  ConnectionSnapshot,
  ConversationDto,
  DaemonEventEnvelope,
  DesktopState,
  Direction,
  JobPartView,
  JobView,
  MarkReadResult,
  MessageDto,
  MessageStatus,
  Preferences,
  PreferencesPatch,
  RpcMethod,
  RpcParams,
  RpcResults,
  SendQuoteResult,
  TransportState,
  WallpaperImportResult,
  WindowBounds,
} from './types';
import { BridgeError, toBridgeError } from './errors';
import {
  compareSeqAsc,
  countUnicodeScalars,
  formatListTime,
  literalIncludes,
  makePreview,
  mergeMessages,
  sortConversations,
  truncateScalars,
} from '../domain/format';

const DAY_MS = 24 * 60 * 60 * 1000;
const HOUR_MS = 60 * 60 * 1000;
const MINUTE_MS = 60 * 1000;

export interface MockMessageSeed {
  id?: string;
  seq?: string;
  peer: string;
  body: string;
  direction?: Direction;
  occurredAt?: string | number;
  receivedAt?: string | number;
  status?: MessageStatus;
  jobRequestId?: string;
  readAt?: string | null;
}

export interface MockIncomingInput {
  peer: string;
  body: string;
  id?: string;
  seq?: string;
  occurredAt?: string | number;
  receivedAt?: string | number;
  readAt?: string | null;
}

/** Constructor knobs for tests and the offline browser preview. */
export interface MockBridgeOptions {
  now?: () => number;
  capabilities?: Partial<Capabilities>;
  connection?: Partial<ConnectionSnapshot>;
  preferences?: Partial<Preferences>;
  messages?: MockMessageSeed[];
  daemonVersion?: string;
  instanceId?: string;
  clipboard?: ClipboardPort;
  desktop?: Partial<DesktopState>;
  wallpaperImportResult?: WallpaperImportResult;
  seed?: 'default' | 'empty';
}

interface StoredQuote extends SendQuoteResult {
  peer: string;
  body: string;
}

export interface MockCloseDecision {
  action: 'minimize' | 'exit';
  remember: boolean;
}

function clone<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

function randomId(): string {
  if (typeof globalThis.crypto?.randomUUID === 'function') {
    return globalThis.crypto.randomUUID();
  }
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function asIso(value: string | number | undefined, fallbackMs: number): string {
  if (typeof value === 'number' && Number.isFinite(value)) return new Date(value).toISOString();
  if (typeof value === 'string' && Number.isFinite(Date.parse(value))) {
    return new Date(Date.parse(value)).toISOString();
  }
  return new Date(fallbackMs).toISOString();
}

function isFiniteInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value) && Number.isFinite(value);
}

function defaultMessages(nowMs: number): MockMessageSeed[] {
  const today = new Date(nowMs);
  today.setHours(0, 0, 0, 0);
  const yesterday1932 = today.getTime() - DAY_MS + (19 * 60 + 32) * MINUTE_MS;
  const yesterday1940 = yesterday1932 + 8 * MINUTE_MS;

  return [
    {
      id: 'demo-msg-0001',
      peer: '13800000002',
      body: '上次的资料已经收到，谢谢你！',
      occurredAt: nowMs - 2 * DAY_MS,
      readAt: new Date(nowMs - 2 * DAY_MS + MINUTE_MS).toISOString(),
    },
    {
      id: 'demo-msg-0002',
      peer: '13800000001',
      body: '周六去北山徒步吗？天气预报说是晴。\n早上八点地铁口见。',
      occurredAt: yesterday1932,
      readAt: new Date(yesterday1932 + MINUTE_MS).toISOString(),
    },
    {
      id: 'demo-msg-0003',
      peer: '13800000001',
      body: '好，周六见。我提前查一下路线。',
      direction: 'out',
      status: 'delivered',
      occurredAt: yesterday1940,
    },
    {
      id: 'demo-msg-0004',
      peer: '10086000',
      body: '【合成演示】本月流量使用已过半，请以运营商官方查询为准。',
      occurredAt: nowMs - 6 * HOUR_MS,
      readAt: new Date(nowMs - 6 * HOUR_MS + MINUTE_MS).toISOString(),
    },
    {
      id: 'demo-msg-0005',
      peer: '106900001234',
      body: '【合成验证码】验证码 482913，5 分钟内有效。请勿转发给他人。',
      occurredAt: nowMs - 70 * MINUTE_MS,
    },
    {
      id: 'demo-msg-0006',
      peer: '10086000',
      body: '【合成演示】您的账单提醒已送达，请以官方渠道为准。',
      occurredAt: nowMs - 30 * MINUTE_MS,
    },
    {
      id: 'demo-msg-0007',
      peer: '13800000001',
      body: '对了，记得穿防滑的鞋子，山顶风大，带件外套。导航到北山公园东门，停车位可能比较紧张，我们尽量早点出发。',
      occurredAt: nowMs - 9 * MINUTE_MS,
    },
    {
      id: 'demo-msg-0008',
      peer: '13800000001',
      body: '好呀！我带水和相机 📷',
      occurredAt: nowMs - 4 * MINUTE_MS,
    },
  ];
}

/**
 * In-memory contract mock. It implements the same wire methods and events as
 * the daemon bridge but never touches hardware, SQLite, the network or real
 * SMS. All defaults are synthetic demo data.
 */
export class MockBridge implements Bridge {
  readonly kind = 'mock' as const;
  readonly calls: Array<{ method: RpcMethod; params: unknown }> = [];

  private readonly now: () => number;
  private readonly clipboardPort: ClipboardPort;
  private snapshot: AppSnapshot;
  private readonly messagesByPeer = new Map<string, MessageDto[]>();
  private readonly jobs = new Map<string, JobView>();
  private readonly quotes = new Map<string, StoredQuote>();
  private readonly daemonListeners = new Set<(event: unknown) => void>();
  private readonly transportListeners = new Set<(state: TransportState) => void>();
  private readonly closeListeners = new Set<() => void>();
  private nextSeq = 1;
  private online = true;
  private desktopState: DesktopState;
  private wallpaperImportResult: WallpaperImportResult;

  lastCloseDecision: MockCloseDecision | null = null;

  constructor(options: MockBridgeOptions = {}) {
    this.now = options.now ?? (() => Date.now());
    const nowMs = this.now();
    this.clipboardPort =
      options.clipboard ??
      ({
        writeText: async (text: string) => {
          if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
            await navigator.clipboard.writeText(text);
            return;
          }
          throw new BridgeError('CLIPBOARD_UNAVAILABLE', '当前环境不支持剪贴板写入');
        },
      } satisfies ClipboardPort);

    this.desktopState = {
      autostart: false,
      autostartSupported: true,
      backgroundUrl: null,
      ...(options.desktop ?? {}),
    };
    this.wallpaperImportResult = options.wallpaperImportResult ?? {
      background: 'sage',
      url: null,
      canceled: false,
    };

    const capabilities: Capabilities = {
      smsReceive: true,
      smsTx: false,
      smsTxReason: 'FIRMWARE_LOCAL_BRIDGE_REQUIRED',
      deliveryReport: false,
      ...(options.capabilities ?? {}),
    };
    if (capabilities.smsTx && capabilities.smsTxReason === 'FIRMWARE_LOCAL_BRIDGE_REQUIRED') {
      capabilities.smsTxReason = null;
    }

    const connection: ConnectionSnapshot = {
      state: 'online',
      port: 'COM3',
      firmwareVersion: '4.2.0',
      since: new Date(nowMs - 2 * HOUR_MS).toISOString(),
      lastValidAt: new Date(nowMs - 5_000).toISOString(),
      lastError: null,
      reason: null,
      ...(options.connection ?? {}),
    };

    const preferences: Preferences = {
      background: '',
      dim: 'none',
      closeAction: '',
      window: null,
      ...(options.preferences ?? {}),
    };

    this.snapshot = {
      schemaVersion: 1,
      protocol: 1,
      revision: 1,
      instanceId: options.instanceId ?? `mock-instance-${randomId().slice(0, 8)}`,
      daemonVersion: options.daemonVersion ?? '0.1.0-mock',
      serverTime: new Date(nowMs).toISOString(),
      connection,
      capabilities,
      send: {
        maxUnicodeScalars: 1080,
        noticeVersion: 1,
        pendingJobIds: [],
      },
      stats: { conversations: 0, messages: 0, unread: 0 },
      preferences,
      conversations: [],
    };

    const seeds = options.messages ?? (options.seed === 'empty' ? [] : defaultMessages(nowMs));
    const ordered = [...seeds].sort((a, b) => {
      const diff = Date.parse(asIso(a.occurredAt, nowMs)) - Date.parse(asIso(b.occurredAt, nowMs));
      if (diff !== 0) return diff;
      return compareSeqAsc(a.seq ?? '', b.seq ?? '');
    });
    for (const seed of ordered) {
      const seq = seed.seq ?? String(this.nextSeq);
      const numericSeq = Number(seq);
      if (Number.isFinite(numericSeq)) this.nextSeq = Math.max(this.nextSeq, numericSeq + 1);
      const direction = seed.direction ?? 'in';
      const message: MessageDto = {
        id: seed.id ?? `seed-${randomId()}`,
        seq,
        peer: seed.peer,
        direction,
        body: seed.body,
        occurredAt: asIso(seed.occurredAt, nowMs),
        receivedAt: asIso(seed.receivedAt ?? seed.occurredAt, nowMs),
        status: seed.status ?? (direction === 'in' ? 'received' : 'queued'),
        readAt: seed.readAt ?? null,
      };
      if (seed.jobRequestId) message.jobRequestId = seed.jobRequestId;
      const list = this.messagesByPeer.get(seed.peer) ?? [];
      this.messagesByPeer.set(seed.peer, mergeMessages(list, [message]));
    }
    for (const peer of [...this.messagesByPeer.keys()]) this.rebuildConversation(peer);
    this.recomputeStats();
  }

  // -------------------------------------------------------------------------
  // Bridge surface
  // -------------------------------------------------------------------------

  async ready(): Promise<void> {}

  async call<M extends RpcMethod>(method: M, params: RpcParams[M]): Promise<RpcResults[M]> {
    this.calls.push({ method, params: clone(params) });
    try {
      const result = await this.dispatch(method, params as unknown);
      return clone(result) as RpcResults[M];
    } catch (error) {
      if (error instanceof BridgeError) throw error;
      throw toBridgeError(error);
    }
  }

  onDaemonEvent(listener: (event: unknown) => void): () => void {
    this.daemonListeners.add(listener);
    return () => this.daemonListeners.delete(listener);
  }

  onTransport(listener: (state: TransportState) => void): () => void {
    this.transportListeners.add(listener);
    return () => this.transportListeners.delete(listener);
  }

  onCloseRequested(listener: () => void): () => void {
    this.closeListeners.add(listener);
    return () => this.closeListeners.delete(listener);
  }

  readonly clipboard: ClipboardPort = {
    writeText: async (text: string): Promise<void> => {
      await this.clipboardPort.writeText(text);
    },
  };

  readonly desktop = {
    getState: async (): Promise<DesktopState> => ({ ...this.desktopState }),
    setAutostart: async (enabled: boolean): Promise<DesktopState> => {
      if (!this.desktopState.autostartSupported) {
        throw new BridgeError('INVALID_ARGUMENT', '当前桌面环境不支持开机自启动');
      }
      this.desktopState = { ...this.desktopState, autostart: enabled };
      return { ...this.desktopState };
    },
    importWallpaper: async (): Promise<WallpaperImportResult> => ({
      ...this.wallpaperImportResult,
    }),
    closeDecision: async (action: 'minimize' | 'exit', remember: boolean): Promise<void> => {
      this.lastCloseDecision = { action, remember };
      if (remember) {
        this.snapshot.preferences = { ...this.snapshot.preferences, closeAction: action };
        this.emitStandard('settings.updated', this.snapshot.preferences);
      }
    },
  };

  // -------------------------------------------------------------------------
  // Test / preview controls (not part of the daemon RPC contract)
  // -------------------------------------------------------------------------

  /** Return a deep copy of the mock daemon's current snapshot. */
  getSnapshot(): AppSnapshot {
    return clone(this.snapshot);
  }

  getDesktopState(): DesktopState {
    return { ...this.desktopState };
  }

  setWallpaperImportResult(result: WallpaperImportResult): void {
    this.wallpaperImportResult = { ...result };
  }

  /** Deliver a raw envelope untouched (for wrong-version / malformed tests). */
  emitRaw(raw: unknown): void {
    for (const listener of [...this.daemonListeners]) listener(raw);
  }

  /** Emit a v1 event with the next revision and caller-provided payload. */
  emitEvent(event: string, data: unknown): DaemonEventEnvelope {
    return this.emitStandard(event, data);
  }

  /** Inject an inbound SMS exactly as the daemon would after a committed write. */
  injectIncoming(input: MockIncomingInput): { message: MessageDto; conversation: ConversationDto } {
    const result = this.addMessage({
      ...input,
      direction: 'in',
      status: 'received',
    });
    if (result.created) {
      const payload = { message: result.message, conversation: result.conversation };
      this.emitStandard('message.received', payload);
    }
    return { message: clone(result.message), conversation: clone(result.conversation) };
  }

  /** Mutate daemon state without emitting (simulates changes missed while offline). */
  appendSilently(input: MockIncomingInput): MessageDto {
    return clone(this.addMessage({ ...input, direction: 'in', status: 'received' }).message);
  }

  updateConnection(patch: Partial<ConnectionSnapshot>): void {
    this.snapshot.connection = { ...this.snapshot.connection, ...patch };
    this.emitStandard('connection.changed', this.snapshot.connection);
  }

  disconnect(message = '本地命名管道已断开'): void {
    this.online = false;
    const state: TransportState = {
      connected: false,
      error: { code: 'DAEMON_UNAVAILABLE', message, retryable: true },
    };
    for (const listener of [...this.transportListeners]) listener(clone(state));
  }

  reconnect(): void {
    this.online = true;
    for (const listener of [...this.transportListeners]) listener({ connected: true, error: null });
  }

  requestClose(): void {
    for (const listener of [...this.closeListeners]) listener();
  }

  // -------------------------------------------------------------------------
  // RPC implementation
  // -------------------------------------------------------------------------

  private ensureOnline(): void {
    if (!this.online) {
      throw new BridgeError('DAEMON_UNAVAILABLE', '后台服务离线（模拟）', true);
    }
  }

  private async dispatch(method: RpcMethod, params: unknown): Promise<unknown> {
    this.ensureOnline();
    const p = (params && typeof params === 'object' ? params : {}) as Record<string, unknown>;
    const nowMs = this.now();

    switch (method) {
      case 'snapshot.get': {
        this.snapshot.serverTime = new Date(nowMs).toISOString();
        return this.snapshot;
      }
      case 'messages.list': {
        const peer = this.requireString(p.peer, 'peer');
        let list = this.messagesByPeer.get(peer) ?? [];
        if (p.beforeId !== undefined) {
          const cursorId = this.requireString(p.beforeId, 'beforeId');
          const cursor = list.find((m) => m.seq === cursorId || m.id === cursorId);
          if (!cursor) throw new BridgeError('INVALID_ARGUMENT', '分页游标不存在');
          const cursorSeq = BigInt(cursor.seq);
          list = list.filter((m) => BigInt(m.seq) < cursorSeq);
        }
        const rawLimit = typeof p.limit === 'number' && Number.isFinite(p.limit) ? p.limit : 100;
        const limit = Math.max(1, Math.min(200, Math.floor(rawLimit)));
        const items = list.slice(-limit);
        const nextBeforeId = list.length > items.length && items.length > 0 ? items[0].seq : null;
        return { items, nextBeforeId };
      }
      case 'conversation.markRead': {
        const peer = this.requireString(p.peer, 'peer');
        const peerMessages = this.messagesByPeer.get(peer);
        if (!peerMessages) throw new BridgeError('NOT_FOUND', '会话不存在');
        let throughSeq: bigint | null = null;
        if (p.throughId !== undefined && p.throughId !== null) {
          const throughId = this.requireString(p.throughId, 'throughId');
          const target = peerMessages.find((m) => m.id === throughId || m.seq === throughId);
          if (!target) throw new BridgeError('INVALID_ARGUMENT', '已读游标不存在');
          throughSeq = BigInt(target.seq);
        }
        let changed = false;
        const nowIso = new Date(nowMs).toISOString();
        for (const message of peerMessages) {
          const unread = message.direction === 'in' && (message.readAt ?? null) === null;
          if (!unread) continue;
          if (throughSeq !== null && BigInt(message.seq) > throughSeq) continue;
          message.readAt = nowIso;
          changed = true;
        }
        const conversation = this.rebuildConversation(peer);
        if (!conversation) throw new BridgeError('NOT_FOUND', '会话不存在');
        this.recomputeStats();
        if (changed) this.emitStandard('conversation.updated', conversation);
        return { peer, unreadCount: conversation.unreadCount, changed } satisfies MarkReadResult;
      }
      case 'conversations.search': {
        const rawQuery = typeof p.query === 'string' ? p.query.trim() : '';
        const rawLimit = typeof p.limit === 'number' && Number.isFinite(p.limit) ? p.limit : 100;
        const limit = Math.max(1, Math.min(100, Math.floor(rawLimit)));
        const peers = this.snapshot.conversations
          .filter((conversation) => {
            if (!rawQuery) return true;
            if (literalIncludes(conversation.peer, rawQuery)) return true;
            const messages = this.messagesByPeer.get(conversation.peer) ?? [];
            return messages.some((message) => literalIncludes(message.body, rawQuery));
          })
          .map((conversation) => conversation.peer)
          .slice(0, limit);
        return { peers };
      }
      case 'send.quote': {
        if (!this.snapshot.capabilities.smsTx) {
          throw new BridgeError('SEND_UNAVAILABLE_FIRMWARE', '当前固件未启用本地发送桥');
        }
        const peer = this.requireString(p.peer, 'peer');
        const body = this.requireString(p.body, 'body');
        if (body.trim().length === 0) throw new BridgeError('INVALID_ARGUMENT', '正文不能为空');
        const scalars = countUnicodeScalars(body);
        if (scalars > this.snapshot.send.maxUnicodeScalars) {
          throw new BridgeError('INVALID_ARGUMENT', '正文超过产品长度上限');
        }
        const parts = Math.max(1, Math.ceil(scalars / 60));
        const quoteId = `mock-quote-${randomId()}`;
        const quote: StoredQuote = {
          quoteId,
          peer,
          body,
          channel: 'usb_local',
          parts,
          noticeVersion: this.snapshot.send.noticeVersion,
          noticeText: `本次通过 SIM 卡运营商短信发送，预计 ${parts} 条，可能按 ${parts} 条扣套餐内短信额度或计费；实际费用以运营商账单为准。是否继续？`,
          expiresAtMs: nowMs + 120_000,
          fingerprint: `mock-fp-${parts}-${scalars}`,
        };
        this.quotes.set(quoteId, quote);
        return quote;
      }
      case 'send.submit': {
        if (!this.snapshot.capabilities.smsTx) {
          throw new BridgeError('SEND_UNAVAILABLE_FIRMWARE', '当前固件未启用本地发送桥');
        }
        const requestId = this.requireString(p.requestId, 'requestId');
        const quoteId = this.requireString(p.quoteId, 'quoteId');
        const peer = this.requireString(p.peer, 'peer');
        const body = this.requireString(p.body, 'body');
        if (p.confirmed !== true) {
          throw new BridgeError('CONFIRMATION_REQUIRED', '必须明确确认费用');
        }
        const existing = this.jobs.get(requestId);
        if (existing) {
          if (existing.peer !== peer || existing.body !== body) {
            throw new BridgeError('REQUEST_ID_CONFLICT', '请求编号已用于其他短信');
          }
          return existing;
        }
        const quote = this.quotes.get(quoteId);
        if (!quote) throw new BridgeError('QUOTE_EXPIRED', '报价不存在或已过期');
        if (nowMs > quote.expiresAtMs) {
          this.quotes.delete(quoteId);
          throw new BridgeError('QUOTE_EXPIRED', '报价已过期');
        }
        if (quote.peer !== peer || quote.body !== body) {
          throw new BridgeError('QUOTE_MISMATCH', '收件人或正文与报价不一致');
        }
        const scalars = Array.from(body);
        const parts: JobPartView[] = [];
        for (let offset = 0, partNo = 1; offset < scalars.length; offset += 60, partNo += 1) {
          parts.push({
            partNo,
            body: scalars.slice(offset, offset + 60).join(''),
            status: 'pending',
            updatedAtMs: nowMs,
          });
        }
        const job: JobView = {
          requestId,
          peer,
          body,
          channel: 'usb_local',
          status: 'queued',
          parts,
          quotedParts: quote.parts,
          noticeVersion: quote.noticeVersion,
          errorCode: null,
          messageId: null,
          confirmedAtMs: nowMs,
          createdAtMs: nowMs,
          updatedAtMs: nowMs,
        };
        this.jobs.set(requestId, job);
        this.snapshot.send.pendingJobIds = [...this.snapshot.send.pendingJobIds, requestId];
        this.quotes.delete(quoteId);
        this.emitStandard('send.updated', job);
        return job;
      }
      case 'send.get': {
        const requestId = this.requireString(p.requestId, 'requestId');
        const job = this.jobs.get(requestId);
        if (!job) throw new BridgeError('NOT_FOUND', '发送作业不存在');
        return job;
      }
      case 'settings.update': {
        const patch = (p.patch && typeof p.patch === 'object' ? p.patch : {}) as PreferencesPatch;
        const next: Preferences = { ...this.snapshot.preferences };
        if (patch.background !== undefined) {
          if (typeof patch.background !== 'string' || patch.background.length > 512) {
            throw new BridgeError('INVALID_ARGUMENT', '壁纸标识无效');
          }
          next.background = patch.background;
        }
        if (patch.dim !== undefined) {
          if (!['none', 'weak', 'strong'].includes(patch.dim)) {
            throw new BridgeError('INVALID_ARGUMENT', '背景浓度无效');
          }
          next.dim = patch.dim;
        }
        if (patch.closeAction !== undefined) {
          if (!['', 'minimize', 'exit'].includes(patch.closeAction)) {
            throw new BridgeError('INVALID_ARGUMENT', '关闭策略无效');
          }
          next.closeAction = patch.closeAction;
        }
        if (patch.window !== undefined) {
          const w = patch.window as Partial<WindowBounds> | null;
          if (
            !w ||
            typeof w !== 'object' ||
            !isFiniteInt(w.w) ||
            !isFiniteInt(w.h) ||
            !isFiniteInt(w.l) ||
            !isFiniteInt(w.t) ||
            w.w < 900 ||
            w.w > 4000 ||
            w.h < 520 ||
            w.h > 3000
          ) {
            throw new BridgeError('INVALID_ARGUMENT', '窗口尺寸超出允许范围');
          }
          next.window = { w: w.w, h: w.h, l: w.l, t: w.t };
        }
        this.snapshot.preferences = next;
        this.emitStandard('settings.updated', next);
        return next;
      }
      case 'system.shutdown': {
        return {};
      }
      default:
        throw new BridgeError('UNKNOWN_METHOD', `未知方法：${String(method)}`);
    }
  }

  // -------------------------------------------------------------------------
  // Internals
  // -------------------------------------------------------------------------

  private requireString(value: unknown, field: string): string {
    if (typeof value !== 'string') {
      throw new BridgeError('INVALID_ARGUMENT', `字段 ${field} 必须是字符串`);
    }
    return value;
  }

  private emitStandard(event: string, data: unknown): DaemonEventEnvelope {
    this.snapshot.revision += 1;
    const frame: DaemonEventEnvelope = {
      v: 1,
      event,
      revision: this.snapshot.revision,
      data: clone(data),
    };
    for (const listener of [...this.daemonListeners]) listener(clone(frame));
    return frame;
  }

  private addMessage(input: {
    peer: string;
    body: string;
    id?: string;
    seq?: string;
    occurredAt?: string | number;
    receivedAt?: string | number;
    direction: Direction;
    status: MessageStatus;
    readAt?: string | null;
  }): { message: MessageDto; conversation: ConversationDto; created: boolean } {
    const nowMs = this.now();
    const peer = input.peer;
    if (typeof peer !== 'string' || typeof input.body !== 'string') {
      throw new BridgeError('INVALID_ARGUMENT', '号码与正文必须是字符串');
    }
    const existingList = this.messagesByPeer.get(peer) ?? [];
    if (input.id) {
      const existing = existingList.find((message) => message.id === input.id);
      if (existing) {
        const conversation = this.rebuildConversation(peer);
        if (!conversation) throw new BridgeError('NOT_FOUND', '会话不存在');
        return { message: existing, conversation, created: false };
      }
    }
    const seq = input.seq ?? String(this.nextSeq);
    const numericSeq = Number(seq);
    if (Number.isFinite(numericSeq)) this.nextSeq = Math.max(this.nextSeq, numericSeq + 1);
    const occurredAt = asIso(input.occurredAt, nowMs);
    const message: MessageDto = {
      id: input.id ?? `mock-msg-${randomId()}`,
      seq,
      peer,
      direction: input.direction,
      body: input.body,
      occurredAt,
      receivedAt: asIso(input.receivedAt ?? occurredAt, nowMs),
      status: input.status,
      readAt: input.readAt ?? null,
    };
    this.messagesByPeer.set(peer, mergeMessages(existingList, [message]));
    const conversation = this.rebuildConversation(peer);
    if (!conversation) throw new BridgeError('NOT_FOUND', '会话不存在');
    this.recomputeStats();
    return { message, conversation, created: true };
  }

  private rebuildConversation(peer: string): ConversationDto | null {
    const list = this.messagesByPeer.get(peer);
    if (!list || list.length === 0) {
      this.snapshot.conversations = this.snapshot.conversations.filter((c) => c.peer !== peer);
      this.messagesByPeer.delete(peer);
      return null;
    }
    const sorted = mergeMessages([], list);
    this.messagesByPeer.set(peer, sorted);
    const last = sorted[sorted.length - 1];
    const unreadCount = sorted.filter(
      (message) => message.direction === 'in' && (message.readAt ?? null) === null,
    ).length;
    const conversation: ConversationDto = {
      peer,
      preview: makePreview(last.body),
      lastMessageAt: last.occurredAt,
      lastMessageId: last.id,
      unreadCount,
    };
    this.snapshot.conversations = sortConversations([
      ...this.snapshot.conversations.filter((c) => c.peer !== peer),
      conversation,
    ]);
    return conversation;
  }

  private recomputeStats(): void {
    let messages = 0;
    let unread = 0;
    for (const list of this.messagesByPeer.values()) {
      messages += list.length;
      unread += list.filter(
        (message) => message.direction === 'in' && (message.readAt ?? null) === null,
      ).length;
    }
    this.snapshot.stats = {
      conversations: this.snapshot.conversations.length,
      messages,
      unread,
    };
  }
}

export function createMockBridge(options: MockBridgeOptions = {}): MockBridge {
  return new MockBridge(options);
}

/** Synthetic demo notification text for the settings preview. */
export const DEMO_NOTIFICATION = {
  peer: '10086000',
  body: '【合成演示 · 非真实短信】您有一条新的服务通知，详情请以官方渠道为准。',
} as const;

/** Helpers exported for tests that need deterministic timestamps. */
export const mockTime = {
  DAY_MS,
  HOUR_MS,
  MINUTE_MS,
  /** Make a local wall-clock timestamp without depending on the host timezone. */
  local(
    year: number,
    month: number,
    day: number,
    hours = 12,
    minutes = 0,
    seconds = 0,
  ): string {
    return new Date(year, month - 1, day, hours, minutes, seconds).toISOString();
  },
  formatPreview(body: string): string {
    return truncateScalars(makePreview(body), 24);
  },
  formatListTime,
};
