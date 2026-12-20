import { useEffect, useReducer, useRef, useState } from 'react';
import {
  BridgeError,
  isDaemonUnavailable,
  parseDaemonEvent,
  rpcErrorText,
  toBridgeError,
} from '../bridge/errors';
import type {
  AppSnapshot,
  Bridge,
  ConnectionSnapshot,
  ConversationDto,
  DesktopState,
  JobView,
  MessageDto,
  Preferences,
  PreferencesPatch,
  SendQuoteResult,
  TransportState,
} from '../bridge/types';
import {
  JOB_STATUS_LABEL,
  compareConversations,
  countUnicodeScalars,
  formatConversationForClipboard,
  sortConversations,
} from '../domain/format';
import { isSafeWallpaperUrl } from '../domain/status';
import {
  createInitialMailboxState,
  getPage,
  mailboxReducer,
  type PageState,
} from './mailbox';

export type ToastTone = 'success' | 'info' | 'error';

export interface ToastMessage {
  id: number;
  tone: ToastTone;
  text: string;
}

export interface QuoteDialogState {
  quote: SendQuoteResult;
  peer: string;
  body: string;
  requestId: string;
  submitting: boolean;
  error: string | null;
  errorCode: string | null;
  expired: boolean;
}

export interface DesktopInfoState {
  loaded: boolean;
  state: DesktopState;
  error: string | null;
}

export interface UseMailboxOptions {
  reconnectIntervalMs?: number;
  searchDebounceMs?: number;
}

const KNOWN_EVENT_NAMES: ReadonlySet<string> = new Set([
  'message.received',
  'message.updated',
  'conversation.updated',
  'connection.changed',
  'send.updated',
  'settings.updated',
  'diagnostic.changed',
  'resync_required',
]);

const CONNECTION_STATES: ReadonlySet<string> = new Set([
  'stopped',
  'locating',
  'connecting',
  'online',
  'degraded',
  'reconnecting',
  'fault',
]);

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === 'object';
}

function isMessageLike(value: unknown): value is MessageDto {
  if (!isRecord(value)) return false;
  return (
    typeof value.id === 'string' &&
    typeof value.seq === 'string' &&
    typeof value.peer === 'string' &&
    (value.direction === 'in' || value.direction === 'out') &&
    typeof value.body === 'string' &&
    typeof value.occurredAt === 'string' &&
    typeof value.receivedAt === 'string' &&
    typeof value.status === 'string'
  );
}

function isConversationLike(value: unknown): value is ConversationDto {
  if (!isRecord(value)) return false;
  return (
    typeof value.peer === 'string' &&
    typeof value.preview === 'string' &&
    typeof value.lastMessageAt === 'string' &&
    typeof value.lastMessageId === 'string' &&
    typeof value.unreadCount === 'number' &&
    Number.isFinite(value.unreadCount)
  );
}

function isConnectionLike(value: unknown): value is ConnectionSnapshot {
  return (
    isRecord(value) && typeof value.state === 'string' && CONNECTION_STATES.has(value.state)
  );
}

function isPreferencesLike(value: unknown): value is Preferences {
  return (
    isRecord(value) &&
    typeof value.background === 'string' &&
    (value.dim === 'none' || value.dim === 'weak' || value.dim === 'strong') &&
    (value.closeAction === '' || value.closeAction === 'minimize' || value.closeAction === 'exit')
  );
}

function isJobLike(value: unknown): value is JobView {
  return (
    isRecord(value) &&
    typeof value.requestId === 'string' &&
    typeof value.peer === 'string' &&
    typeof value.body === 'string' &&
    typeof value.status === 'string' &&
    Array.isArray(value.parts)
  );
}

function createRequestId(): string {
  if (typeof globalThis.crypto?.randomUUID === 'function') {
    return globalThis.crypto.randomUUID();
  }
  return `req-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function canAutoMarkRead(): boolean {
  return (
    typeof document === 'undefined' ||
    (document.visibilityState === 'visible' && document.hasFocus())
  );
}

const DEFAULT_DESKTOP_STATE: DesktopState = {
  autostart: false,
  autostartSupported: false,
  backgroundUrl: null,
};

export function useMailbox(bridge: Bridge, options: UseMailboxOptions = {}) {
  const [state, dispatch] = useReducer(mailboxReducer, undefined, createInitialMailboxState);
  const stateRef = useRef(state);
  stateRef.current = state;

  // ---------------------------------------------------------------- toasts
  const [toast, setToast] = useState<ToastMessage | null>(null);
  const toastSeqRef = useRef(0);
  const toastTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  function showToast(
    text: string,
    tone: ToastTone = 'info',
    opts: { durationMs?: number } = {},
  ): void {
    toastSeqRef.current += 1;
    const id = toastSeqRef.current;
    setToast({ id, tone, text });
    if (toastTimerRef.current) clearTimeout(toastTimerRef.current);
    toastTimerRef.current = setTimeout(
      () => {
        setToast((current) => (current?.id === id ? null : current));
      },
      opts.durationMs ?? (tone === 'error' ? 6500 : 3600),
    );
  }

  function dismissToast(): void {
    if (toastTimerRef.current) clearTimeout(toastTimerRef.current);
    setToast(null);
  }

  // ----------------------------------------------------------- composer/quote
  const [quoteBusy, setQuoteBusy] = useState(false);
  const [quoteDialog, setQuoteDialog] = useState<QuoteDialogState | null>(null);
  const [composerError, setComposerError] = useState<string | null>(null);
  const quoteBusyRef = useRef(false);
  const quoteDialogRef = useRef<QuoteDialogState | null>(null);
  quoteDialogRef.current = quoteDialog;
  const quoteSeqRef = useRef(0);
  const submittingRef = useRef(false);

  // ------------------------------------------------------------ desktop state
  const [desktopInfo, setDesktopInfo] = useState<DesktopInfoState>({
    loaded: false,
    state: DEFAULT_DESKTOP_STATE,
    error: null,
  });
  const desktopInfoRef = useRef(desktopInfo);
  desktopInfoRef.current = desktopInfo;
  const [settingsBusy, setSettingsBusy] = useState(false);
  const settingsBusyRef = useRef(false);
  const [autostartBusy, setAutostartBusy] = useState(false);
  const autostartBusyRef = useRef(false);

  // ------------------------------------------------------------- close prompt
  const [closeDialogOpen, setCloseDialogOpen] = useState(false);
  const [closeBusy, setCloseBusy] = useState(false);
  const [closeError, setCloseError] = useState<string | null>(null);
  const closeBusyRef = useRef(false);

  // -------------------------------------------------------------------- refs
  const loadingPeersRef = useRef<Set<string>>(new Set());
  const syncInFlightRef = useRef<Promise<void> | null>(null);
  const lastRevisionRef = useRef<number | null>(null);
  const pendingEventsRef = useRef<unknown[]>([]);
  const searchSeqRef = useRef(0);
  const syncRef = useRef<(reason?: string) => Promise<void>>(async () => {});
  const handleDaemonEventRef = useRef<(raw: unknown) => void>(() => {});
  const handleTransportRef = useRef<(next: TransportState) => void>(() => {});
  const closeRequestRef = useRef<() => void>(() => {});

  // -------------------------------------------------------------- RPC helpers
  function markOffline(error: unknown): void {
    const err = toBridgeError(error);
    dispatch({
      type: 'TRANSPORT_OFFLINE',
      error: { code: err.code, message: rpcErrorText(err, '后台服务离线') },
    });
  }

  async function ensureMessages(
    peer: string,
    epoch: number,
    older = false,
    beforeId?: string,
  ): Promise<void> {
    const key = `${epoch}:${older ? 'older' : 'initial'}:${peer}`;
    if (loadingPeersRef.current.has(key)) return;
    loadingPeersRef.current.add(key);
    dispatch({ type: 'MESSAGES_LOADING', peer, epoch, older });
    try {
      const result =
        older && beforeId
          ? await bridge.call('messages.list', { peer, beforeId, limit: 100 })
          : await bridge.call('messages.list', { peer, limit: 100 });
      dispatch({
        type: 'MESSAGES_LOADED',
        peer,
        epoch,
        items: Array.isArray(result.items) ? result.items : [],
        nextBeforeId: result.nextBeforeId ?? null,
        older,
      });
    } catch (error) {
      if (isDaemonUnavailable(error)) markOffline(error);
      dispatch({
        type: 'MESSAGES_ERROR',
        peer,
        epoch,
        message: rpcErrorText(error, '加载消息失败'),
        older,
      });
    } finally {
      loadingPeersRef.current.delete(key);
    }
  }

  async function markRead(
    peer: string,
    throughId?: string,
    opts: { silent?: boolean; announce?: boolean; fromSnapshot?: boolean } = {},
  ): Promise<void> {
    const current = stateRef.current;
    if (!opts.fromSnapshot && current.transport !== 'connected') {
      if (opts.announce) showToast('后台服务离线，当前为只读缓存，不能修改已读状态', 'error');
      return;
    }
    try {
      const params = throughId ? { peer, throughId } : { peer };
      const result = await bridge.call('conversation.markRead', params);
      dispatch({ type: 'READ_RESULT', peer: result.peer, unreadCount: result.unreadCount });
      if (opts.announce) {
        showToast(result.changed ? '已标为已读' : '会话已是已读状态', 'success');
      }
    } catch (error) {
      if (isDaemonUnavailable(error)) markOffline(error);
      if (!opts.silent || opts.announce) {
        showToast(`标记已读失败：${rpcErrorText(error, '请稍后重试')}`, 'error');
      }
    }
  }

  function applySnapshot(snapshot: AppSnapshot): void {
    const previous = stateRef.current;
    lastRevisionRef.current = snapshot.revision;
    const sorted = sortConversations(snapshot.conversations);
    const normalized: AppSnapshot = { ...snapshot, conversations: sorted };
    const keep =
      previous.selectedPeer && sorted.some((c) => c.peer === previous.selectedPeer)
        ? previous.selectedPeer
        : (sorted[0]?.peer ?? null);
    const nextEpoch = previous.epoch + 1;
    dispatch({ type: 'SNAPSHOT_LOADED', snapshot: normalized, selectedPeer: keep });
    if (keep) {
      void ensureMessages(keep, nextEpoch);
      const conversation = sorted.find((c) => c.peer === keep);
      if (
        conversation &&
        conversation.unreadCount > 0 &&
        canAutoMarkRead() &&
        !quoteDialogRef.current
      ) {
        void markRead(keep, conversation.lastMessageId, { silent: true, fromSnapshot: true });
      }
    }
  }

  async function syncFromDaemon(reason = 'manual'): Promise<void> {
    if (syncInFlightRef.current) return syncInFlightRef.current;
    const run = (async () => {
      if (reason !== 'boot') dispatch({ type: 'SYNC_STARTED' });
      try {
        const snapshot = await bridge.call('snapshot.get', {});
        applySnapshot(snapshot);
      } catch (error) {
        const err = toBridgeError(error);
        const fatal =
          err.code === 'PROTOCOL_INCOMPATIBLE' ||
          err.code === 'BAD_FRAME' ||
          err.code === 'NOT_AUTHENTICATED' ||
          (!err.retryable &&
            err.code !== 'DAEMON_UNAVAILABLE' &&
            err.code !== 'BRIDGE_ERROR');
        dispatch({
          type: 'SNAPSHOT_FAILED',
          error: { code: err.code, message: rpcErrorText(err, '无法获取后台快照') },
          fatal,
        });
      } finally {
        syncInFlightRef.current = null;
        if (pendingEventsRef.current.length > 0) {
          window.setTimeout(() => {
            const pending = pendingEventsRef.current.splice(0);
            for (const raw of pending) handleDaemonEventRef.current(raw);
          }, 0);
        }
      }
    })();
    syncInFlightRef.current = run;
    await run;
  }

  // ------------------------------------------------------------- event handlers
  function handleDaemonEvent(raw: unknown): void {
    const envelope = parseDaemonEvent(raw, KNOWN_EVENT_NAMES);
    if (!envelope) return; // unknown protocol major: ignore entirely
    if (lastRevisionRef.current === null) return;
    if (syncInFlightRef.current) {
      const queued = pendingEventsRef.current;
      if (queued.length >= 256) queued.shift();
      queued.push(raw);
      return;
    }
    const current = stateRef.current;
    if (current.phase === 'fatal') return;
    const lastRevision = lastRevisionRef.current;
    if (envelope.revision <= lastRevision) return;

    if (envelope.event === 'resync_required') {
      void syncFromDaemon('resync-required');
      return;
    }
    if (envelope.revision > lastRevision + 1) {
      void syncFromDaemon('revision-gap');
      return;
    }
    if (!envelope.known) {
      lastRevisionRef.current = envelope.revision;
      dispatch({ type: 'SET_REVISION', revision: envelope.revision });
      return;
    }

    const { data, revision, event } = envelope;
    lastRevisionRef.current = revision;
    switch (event) {
      case 'message.received': {
        if (
          !isRecord(data) ||
          !isMessageLike(data.message) ||
          !isConversationLike(data.conversation) ||
          data.message.peer !== data.conversation.peer
        ) {
          dispatch({ type: 'SET_REVISION', revision });
          return;
        }
        const message = data.message;
        const conversation = data.conversation;
        const visible = canAutoMarkRead();
        const autoSelect =
          visible &&
          !quoteDialogRef.current &&
          current.selectedPeer !== message.peer;
        const clearSearch = autoSelect && current.searchQuery.trim().length > 0;
        dispatch({
          type: 'INCOMING',
          revision,
          message,
          conversation,
          autoSelect,
          clearSearch,
        });
        if (autoSelect) {
          const page = current.pages[message.peer];
          if (!page?.loaded && !page?.loading) void ensureMessages(message.peer, current.epoch);
        }
        if (
          visible &&
          !quoteDialogRef.current &&
          (autoSelect || current.selectedPeer === message.peer)
        ) {
          void markRead(message.peer, message.id, { silent: true });
        }
        return;
      }
      case 'message.updated': {
        if (!isRecord(data) || !isMessageLike(data.message)) {
          dispatch({ type: 'SET_REVISION', revision });
          return;
        }
        dispatch({ type: 'MESSAGE_UPDATED', revision, message: data.message });
        return;
      }
      case 'conversation.updated': {
        if (!isConversationLike(data)) {
          dispatch({ type: 'SET_REVISION', revision });
          return;
        }
        dispatch({ type: 'CONVERSATION_UPDATED', revision, conversation: data });
        return;
      }
      case 'connection.changed': {
        if (!isConnectionLike(data)) {
          dispatch({ type: 'SET_REVISION', revision });
          return;
        }
        dispatch({ type: 'CONNECTION_CHANGED', revision, connection: data });
        return;
      }
      case 'send.updated': {
        if (!isJobLike(data)) {
          dispatch({ type: 'SET_REVISION', revision });
          return;
        }
        dispatch({ type: 'SEND_UPDATED', revision, job: data });
        if (
          data.status === 'failed' &&
          data.parts.every((part) => part.status === 'failed' || part.status === 'pending')
        ) {
          dispatch({ type: 'RESTORE_DRAFT_IF_EMPTY', peer: data.peer, body: data.body });
          showToast('发送失败，正文已保留在草稿中', 'error');
        } else if (data.status === 'unknown' || data.status === 'partial_failed') {
          showToast(`发送状态：${JOB_STATUS_LABEL[data.status] ?? '状态未知'}`, 'error');
        }
        return;
      }
      case 'settings.updated': {
        if (!isPreferencesLike(data)) {
          dispatch({ type: 'SET_REVISION', revision });
          return;
        }
        dispatch({ type: 'SETTINGS_UPDATED', revision, preferences: data });
        return;
      }
      case 'diagnostic.changed': {
        dispatch({ type: 'SET_REVISION', revision });
        return;
      }
      default: {
        dispatch({ type: 'SET_REVISION', revision });
      }
    }
  }

  function handleTransport(next: TransportState): void {
    if (next.connected) {
      if (stateRef.current.transport !== 'connected') {
        void syncFromDaemon('transport-reconnected');
      }
      return;
    }
    const error = next.error
      ? { code: next.error.code, message: rpcErrorText(next.error, '后台服务离线') }
      : { code: 'DAEMON_UNAVAILABLE', message: '后台服务离线' };
    pendingEventsRef.current = [];
    dispatch({ type: 'TRANSPORT_OFFLINE', error });
  }

  // Assign fresh closures for long-lived subscriptions and timers.
  syncRef.current = syncFromDaemon;
  handleDaemonEventRef.current = handleDaemonEvent;
  handleTransportRef.current = handleTransport;
  closeRequestRef.current = () => {
    setCloseError(null);
    setCloseDialogOpen(true);
  };

  // -------------------------------------------------------------------- effects
  useEffect(() => {
    let cancelled = false;
    const offEvent = bridge.onDaemonEvent((raw) => handleDaemonEventRef.current(raw));
    const offTransport = bridge.onTransport((next) => handleTransportRef.current(next));
    const offClose = bridge.onCloseRequested(() => closeRequestRef.current());
    void (async () => {
      try {
        await bridge.ready();
      } catch (error) {
        if (!cancelled) {
          const err = toBridgeError(error);
          dispatch({
            type: 'SNAPSHOT_FAILED',
            error: {
              code: 'BRIDGE_EVENTS_UNAVAILABLE',
              message: rpcErrorText(err, '无法订阅桌面事件，实时短信不可用'),
            },
            fatal: true,
          });
        }
        return;
      }
      if (cancelled) return;
      await syncRef.current('boot');
    })();
    return () => {
      cancelled = true;
      offEvent();
      offTransport();
      offClose();
      bridge.dispose?.();
    };
  }, [bridge]);

  useEffect(() => {
    if (state.phase === 'fatal' || state.transport !== 'offline') return;
    const intervalMs = options.reconnectIntervalMs ?? 2500;
    const timer = window.setInterval(() => {
      void syncRef.current('auto-reconnect');
    }, intervalMs);
    return () => window.clearInterval(timer);
  }, [state.phase, state.transport, options.reconnectIntervalMs]);

  const hasSnapshot = state.snapshot !== null;
  useEffect(() => {
    const rawQuery = state.searchQuery;
    const query = rawQuery.trim();
    if (!query) return;
    if (state.transport !== 'connected' || !hasSnapshot) {
      dispatch({
        type: 'SEARCH_FAILED',
        query: rawQuery,
        message: '后台服务离线，仅搜索已缓存摘要',
      });
      return;
    }
    let cancelled = false;
    searchSeqRef.current += 1;
    const sequence = searchSeqRef.current;
    const delay = options.searchDebounceMs ?? 120;
    const timer = setTimeout(() => {
      if (cancelled) return;
      dispatch({ type: 'SEARCH_STARTED', query: rawQuery });
      void (async () => {
        try {
          const result = await bridge.call('conversations.search', { query, limit: 100 });
          if (cancelled || sequence !== searchSeqRef.current) return;
          dispatch({
            type: 'SEARCH_RESULTS',
            query: rawQuery,
            peers: Array.isArray(result.peers) ? result.peers : [],
          });
        } catch (error) {
          if (cancelled || sequence !== searchSeqRef.current) return;
          if (isDaemonUnavailable(error)) markOffline(error);
          dispatch({
            type: 'SEARCH_FAILED',
            query: rawQuery,
            message: rpcErrorText(error, '检索失败'),
          });
        }
      })();
    }, delay);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [state.searchQuery, state.transport, state.epoch, hasSnapshot, bridge, options.searchDebounceMs]);

  useEffect(() => {
    let active = true;
    bridge.desktop
      .getState()
      .then((desktop) => {
        if (!active) return;
        setDesktopInfo({
          loaded: true,
          state: {
            autostart: Boolean(desktop.autostart),
            autostartSupported: Boolean(desktop.autostartSupported),
            backgroundUrl:
              typeof desktop.backgroundUrl === 'string' && desktop.backgroundUrl.length > 0
                ? desktop.backgroundUrl
                : null,
          },
          error: null,
        });
      })
      .catch((error: unknown) => {
        if (!active) return;
        setDesktopInfo((prev) => ({
          loaded: true,
          state: { ...prev.state, autostartSupported: false },
          error: rpcErrorText(error, '无法读取系统设置状态'),
        }));
      });
    return () => {
      active = false;
    };
  }, [bridge]);

  useEffect(() => {
    setComposerError(null);
  }, [state.selectedPeer]);

  useEffect(() => {
    return () => {
      if (toastTimerRef.current) clearTimeout(toastTimerRef.current);
      quoteSeqRef.current += 1;
    };
  }, []);

  // -------------------------------------------------------------------- actions
  function selectConversation(peer: string): void {
    const current = stateRef.current;
    if (!current.snapshot) return;
    const conversation = current.snapshot.conversations.find((item) => item.peer === peer);
    if (!conversation) return;
    dispatch({ type: 'SELECT_PEER', peer });
    const page = current.pages[peer];
    if (!page?.loaded && !page?.loading) void ensureMessages(peer, current.epoch);
    if (current.transport === 'connected' && conversation.unreadCount > 0) {
      void markRead(peer, conversation.lastMessageId, { silent: true });
    }
  }

  function markSelectedRead(): void {
    const current = stateRef.current;
    if (!current.selectedPeer) return;
    void markRead(current.selectedPeer, undefined, { announce: true });
  }

  async function copyAll(): Promise<void> {
    const current = stateRef.current;
    const peer = current.selectedPeer;
    if (!peer) return;
    const messages = current.messagesByPeer[peer] ?? [];
    if (messages.length === 0) return;
    try {
      await bridge.clipboard.writeText(formatConversationForClipboard(messages));
      showToast('已复制整个会话到剪贴板', 'success');
    } catch (error) {
      showToast(`复制失败：${rpcErrorText(error, '无法写入剪贴板')}`, 'error');
    }
  }

  function loadOlder(): void {
    const current = stateRef.current;
    const peer = current.selectedPeer;
    if (!peer) return;
    const page = getPage(current, peer);
    if (!page.nextBeforeId || page.loadingOlder || page.loading) return;
    void ensureMessages(peer, current.epoch, true, page.nextBeforeId);
  }

  function retrySelectedMessages(): void {
    const current = stateRef.current;
    const peer = current.selectedPeer;
    if (!peer) return;
    if (current.transport !== 'connected') {
      void syncFromDaemon('manual-retry');
      return;
    }
    void ensureMessages(peer, current.epoch);
  }

  function retryConnection(): void {
    void syncFromDaemon('manual-retry');
  }

  function setSearchQuery(query: string): void {
    dispatch({ type: 'SET_SEARCH_QUERY', query });
  }

  function updateDraft(value: string): void {
    const peer = stateRef.current.selectedPeer;
    if (!peer) return;
    dispatch({ type: 'SET_DRAFT', peer, value });
    if (composerError) setComposerError(null);
  }

  async function requestQuote(peer: string, rawBody: string): Promise<void> {
    if (quoteBusyRef.current || submittingRef.current) return;
    const current = stateRef.current;
    const snapshot = current.snapshot;
    const body = rawBody.trim();
    if (!snapshot) return;
    if (current.transport !== 'connected') {
      setComposerError('后台服务离线，当前为只读缓存，无法发送；草稿已保留。');
      return;
    }
    if (!snapshot.capabilities.smsTx) {
      setComposerError('当前固件只支持接收；安全本地发送需更新固件。');
      return;
    }
    if (!body) {
      setComposerError('请输入短信内容（纯空白不会发送）。');
      return;
    }
    const scalars = countUnicodeScalars(body);
    if (scalars > snapshot.send.maxUnicodeScalars) {
      setComposerError(
        `正文有 ${scalars} 个字符，超过上限 ${snapshot.send.maxUnicodeScalars}；请缩短后再发送，不会自动截断。`,
      );
      return;
    }

    quoteBusyRef.current = true;
    setQuoteBusy(true);
    setComposerError(null);
    quoteSeqRef.current += 1;
    const sequence = quoteSeqRef.current;
    const requestId = createRequestId();
    try {
      const quote = await bridge.call('send.quote', { peer, body });
      if (sequence !== quoteSeqRef.current) return;
      setQuoteDialog({
        quote,
        peer,
        body,
        requestId,
        submitting: false,
        error: null,
        errorCode: null,
        expired: false,
      });
    } catch (error) {
      if (sequence !== quoteSeqRef.current) return;
      if (isDaemonUnavailable(error)) markOffline(error);
      setComposerError(`获取报价失败：${rpcErrorText(error, '请稍后重试')}`);
    } finally {
      if (sequence === quoteSeqRef.current) {
        quoteBusyRef.current = false;
        setQuoteBusy(false);
      }
    }
  }

  async function confirmQuote(): Promise<void> {
    const dialog = quoteDialogRef.current;
    if (!dialog || dialog.submitting || submittingRef.current) return;
    if (stateRef.current.transport !== 'connected') {
      setQuoteDialog((prev) =>
        prev
          ? {
              ...prev,
              error: '后台服务离线，当前为只读缓存；草稿已保留。',
              errorCode: 'DAEMON_UNAVAILABLE',
            }
          : prev,
      );
      return;
    }
    if (dialog.expired || Date.now() > dialog.quote.expiresAtMs) {
      setQuoteDialog((prev) =>
        prev
          ? {
              ...prev,
              expired: true,
              error: '报价已过期，请重新获取报价',
              errorCode: 'QUOTE_EXPIRED',
            }
          : prev,
      );
      return;
    }

    submittingRef.current = true;
    setQuoteDialog((prev) =>
      prev ? { ...prev, submitting: true, error: null, errorCode: null } : prev,
    );
    try {
      const job = await bridge.call('send.submit', {
        requestId: dialog.requestId,
        quoteId: dialog.quote.quoteId,
        peer: dialog.peer,
        body: dialog.body,
        confirmed: true,
      });
      dispatch({ type: 'SEND_UPDATED', job });
      dispatch({ type: 'CLEAR_DRAFT_IF_MATCH', peer: dialog.peer, body: dialog.body });
      quoteSeqRef.current += 1;
      setQuoteDialog(null);
      showToast(`已创建发送作业：${JOB_STATUS_LABEL[job.status] ?? '状态未知'}`, 'success');
    } catch (error) {
      const err = toBridgeError(error);
      if (err.code === 'DAEMON_UNAVAILABLE') markOffline(err);
      const message =
        err.code === 'QUOTE_EXPIRED'
          ? '报价已过期，请重新获取报价'
          : err.code === 'QUOTE_MISMATCH'
            ? '收件人、正文或报价信息已变化，请重新获取报价'
            : rpcErrorText(err, '提交发送失败，草稿已保留');
      setQuoteDialog((prev) =>
        prev
          ? {
              ...prev,
              submitting: false,
              error: message,
              errorCode: err.code,
              expired: prev.expired || err.code === 'QUOTE_EXPIRED',
            }
          : prev,
      );
    } finally {
      submittingRef.current = false;
    }
  }

  function cancelQuote(): void {
    if (submittingRef.current) return;
    quoteSeqRef.current += 1;
    setQuoteDialog(null);
    setComposerError(null);
  }

  function retryQuote(): void {
    const dialog = quoteDialogRef.current;
    if (!dialog || submittingRef.current) return;
    quoteSeqRef.current += 1;
    setQuoteDialog(null);
    setComposerError(null);
    void requestQuote(dialog.peer, dialog.body);
  }

  function dismissComposerError(): void {
    setComposerError(null);
  }

  // ------------------------------------------------------------- settings/OS
  async function updatePreferences(
    patch: PreferencesPatch,
    successText = '设置已保存',
  ): Promise<boolean> {
    if (settingsBusyRef.current) return false;
    if (stateRef.current.transport !== 'connected') {
      showToast('后台服务离线，当前为只读缓存，暂不能修改设置', 'error');
      return false;
    }
    settingsBusyRef.current = true;
    setSettingsBusy(true);
    try {
      const preferences = await bridge.call('settings.update', { patch });
      dispatch({ type: 'SETTINGS_UPDATED', preferences });
      showToast(successText, 'success');
      return true;
    } catch (error) {
      if (isDaemonUnavailable(error)) markOffline(error);
      showToast(`保存设置失败：${rpcErrorText(error, '请稍后重试')}`, 'error');
      return false;
    } finally {
      settingsBusyRef.current = false;
      setSettingsBusy(false);
    }
  }

  async function importWallpaper(): Promise<void> {
    if (settingsBusyRef.current) return;
    if (stateRef.current.transport !== 'connected') {
      showToast('后台服务离线，当前为只读缓存，暂不能导入壁纸', 'error');
      return;
    }
    settingsBusyRef.current = true;
    setSettingsBusy(true);
    const previousUrl = desktopInfoRef.current.state.backgroundUrl ?? null;
    try {
      const result = await bridge.desktop.importWallpaper();
      if (result.canceled || !result.background) return;
      const nextUrl =
        typeof result.url === 'string' && isSafeWallpaperUrl(result.url) ? result.url : null;
      setDesktopInfo((prev) => ({
        ...prev,
        loaded: true,
        state: { ...prev.state, backgroundUrl: nextUrl },
        error: null,
      }));
      const preferences = await bridge.call('settings.update', {
        patch: { background: result.background },
      });
      dispatch({ type: 'SETTINGS_UPDATED', preferences });
      showToast(
        bridge.kind === 'mock' ? '演示：已模拟导入壁纸并保存' : '壁纸已导入并保存',
        'success',
      );
    } catch (error) {
      setDesktopInfo((prev) => ({
        ...prev,
        state: { ...prev.state, backgroundUrl: previousUrl },
      }));
      if (isDaemonUnavailable(error)) markOffline(error);
      showToast(`导入壁纸失败：${rpcErrorText(error, '请检查图片格式')}`, 'error');
    } finally {
      settingsBusyRef.current = false;
      setSettingsBusy(false);
    }
  }

  async function setAutostart(enabled: boolean): Promise<void> {
    if (autostartBusyRef.current) return;
    if (stateRef.current.transport !== 'connected') {
      showToast('后台服务离线，当前为只读缓存，暂不能修改开机自启动', 'error');
      return;
    }
    autostartBusyRef.current = true;
    setAutostartBusy(true);
    try {
      const next = await bridge.desktop.setAutostart(enabled);
      setDesktopInfo((prev) => ({
        ...prev,
        loaded: true,
        state: {
          autostart: Boolean(next.autostart),
          autostartSupported: Boolean(next.autostartSupported),
          backgroundUrl:
            typeof next.backgroundUrl === 'string' && next.backgroundUrl.length > 0
              ? next.backgroundUrl
              : prev.state.backgroundUrl,
        },
        error: null,
      }));
      showToast(next.autostart ? '已开启开机自启动' : '已关闭开机自启动', 'success');
    } catch (error) {
      showToast(`修改开机自启动失败：${rpcErrorText(error, '请稍后重试')}`, 'error');
    } finally {
      autostartBusyRef.current = false;
      setAutostartBusy(false);
    }
  }

  async function resolveCloseDecision(
    action: 'minimize' | 'exit',
    remember: boolean,
  ): Promise<void> {
    if (closeBusyRef.current) return;
    closeBusyRef.current = true;
    setCloseBusy(true);
    setCloseError(null);
    try {
      await bridge.desktop.closeDecision(action, remember);
      setCloseDialogOpen(false);
    } catch (error) {
      setCloseError(rpcErrorText(error, '关闭操作失败'));
    } finally {
      closeBusyRef.current = false;
      setCloseBusy(false);
    }
  }

  function cancelCloseDialog(): void {
    if (closeBusyRef.current) return;
    setCloseDialogOpen(false);
    setCloseError(null);
  }

  // ------------------------------------------------------------ derived values
  const snapshot = state.snapshot;
  const selectedConversation: ConversationDto | null =
    state.selectedPeer && snapshot
      ? (snapshot.conversations.find((c) => c.peer === state.selectedPeer) ?? null)
      : null;
  const selectedMessages: MessageDto[] = state.selectedPeer
    ? (state.messagesByPeer[state.selectedPeer] ?? [])
    : [];
  const selectedPage: PageState = state.selectedPeer
    ? getPage(state, state.selectedPeer)
    : { loaded: false, loading: false, loadingOlder: false, nextBeforeId: null, error: null };
  const selectedDraft = state.selectedPeer ? (state.drafts[state.selectedPeer] ?? '') : '';
  const visibleConversations: ConversationDto[] = (() => {
    if (!snapshot) return [];
    const list = sortConversations(snapshot.conversations).sort(compareConversations);
    const query = state.searchQuery.trim();
    if (!query) return list;
    const backendHits = state.searchPeers ? new Set(state.searchPeers) : null;
    return list.filter((conversation) => {
      if (backendHits?.has(conversation.peer)) return true;
      // Local fallback keeps filtering responsive/offline: exact peer, summary
      // preview and any messages already cached for this thread.
      const localMatch =
        literalMatch(conversation.peer, query) ||
        literalMatch(conversation.preview, query) ||
        (state.messagesByPeer[conversation.peer] ?? []).some((message) =>
          literalMatch(message.body, query),
        );
      return localMatch || (state.searchPeers === null && state.searchLoading);
    });
  })();

  return {
    state,
    snapshot,
    selectedConversation,
    selectedMessages,
    selectedPage,
    selectedDraft,
    visibleConversations,
    online: state.transport === 'connected',
    toast,
    showToast,
    dismissToast,
    selectConversation,
    markSelectedRead,
    copyAll,
    loadOlder,
    retrySelectedMessages,
    retryConnection,
    setSearchQuery,
    updateDraft,
    quoteBusy,
    quoteDialog,
    composerError,
    requestQuote,
    confirmQuote,
    cancelQuote,
    retryQuote,
    dismissComposerError,
    desktopInfo,
    settingsBusy,
    updatePreferences,
    importWallpaper,
    autostartBusy,
    setAutostart,
    closeDialogOpen,
    closeBusy,
    closeError,
    openCloseDialog: () => {
      setCloseError(null);
      setCloseDialogOpen(true);
    },
    cancelCloseDialog,
    resolveCloseDecision,
  };
}

function literalMatch(haystack: string, needle: string): boolean {
  return haystack.toLocaleLowerCase().includes(needle.toLocaleLowerCase());
}

export type MailboxController = ReturnType<typeof useMailbox>;

// Re-exported for tests that want to assert wire-level error handling without
// importing the bridge module directly.
export { BridgeError };
