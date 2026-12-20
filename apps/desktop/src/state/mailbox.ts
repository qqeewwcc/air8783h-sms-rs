import type {
  AppSnapshot,
  ConnectionSnapshot,
  ConversationDto,
  JobView,
  MessageDto,
  Preferences,
} from '../bridge/types';
import { mergeMessages, sortConversations } from '../domain/format';

export type Phase = 'booting' | 'ready' | 'fatal';
export type TransportStatus = 'connecting' | 'connected' | 'offline';

export interface TransportError {
  code: string;
  message: string;
}

export interface PageState {
  loaded: boolean;
  loading: boolean;
  loadingOlder: boolean;
  nextBeforeId: string | null;
  error: string | null;
}

export interface MailboxState {
  phase: Phase;
  fatalError: string | null;
  transport: TransportStatus;
  transportError: TransportError | null;
  syncing: boolean;
  snapshot: AppSnapshot | null;
  lastRevision: number;
  /** Bumped whenever a full snapshot is applied; stale RPC replies are dropped. */
  epoch: number;
  selectedPeer: string | null;
  messagesByPeer: Record<string, MessageDto[]>;
  pages: Record<string, PageState>;
  drafts: Record<string, string>;
  jobs: Record<string, JobView>;
  searchQuery: string;
  searchPeers: string[] | null;
  searchLoading: boolean;
  searchError: string | null;
  leftScrollNonce: number;
  rightScrollNonce: number;
}

export function createInitialMailboxState(): MailboxState {
  return {
    phase: 'booting',
    fatalError: null,
    transport: 'connecting',
    transportError: null,
    syncing: false,
    snapshot: null,
    lastRevision: 0,
    epoch: 0,
    selectedPeer: null,
    messagesByPeer: {},
    pages: {},
    drafts: {},
    jobs: {},
    searchQuery: '',
    searchPeers: null,
    searchLoading: false,
    searchError: null,
    leftScrollNonce: 0,
    rightScrollNonce: 0,
  };
}

const EMPTY_PAGE: PageState = {
  loaded: false,
  loading: false,
  loadingOlder: false,
  nextBeforeId: null,
  error: null,
};

export function getPage(state: MailboxState, peer: string): PageState {
  return state.pages[peer] ?? EMPTY_PAGE;
}

function isTerminalJob(status: JobView['status']): boolean {
  return status === 'delivered' || status === 'partial_failed' || status === 'failed' || status === 'unknown';
}

function normalizeSnapshot(snapshot: AppSnapshot): AppSnapshot {
  return {
    ...snapshot,
    conversations: sortConversations(snapshot.conversations),
    send: {
      ...snapshot.send,
      pendingJobIds: [...(snapshot.send.pendingJobIds ?? [])],
    },
  };
}

function replaceConversation(
  snapshot: AppSnapshot,
  conversation: ConversationDto,
  extra: { countNewConversation?: boolean } = {},
): { snapshot: AppSnapshot; existed: boolean; previousUnread: number } {
  const existing = snapshot.conversations.find((item) => item.peer === conversation.peer);
  const previousUnread = existing?.unreadCount ?? 0;
  const existed = Boolean(existing);
  const conversations = sortConversations([
    ...snapshot.conversations.filter((item) => item.peer !== conversation.peer),
    conversation,
  ]);
  const unread = Math.max(0, snapshot.stats.unread - previousUnread + conversation.unreadCount);
  const conversationsCount = existed
    ? snapshot.stats.conversations
    : snapshot.stats.conversations + (extra.countNewConversation === false ? 0 : 1);
  return {
    snapshot: {
      ...snapshot,
      conversations,
      stats: {
        ...snapshot.stats,
        conversations: conversationsCount,
        unread,
      },
    },
    existed,
    previousUnread,
  };
}

export type MailboxAction =
  | {
      type: 'SNAPSHOT_LOADED';
      snapshot: AppSnapshot;
      selectedPeer: string | null;
    }
  | {
      type: 'SNAPSHOT_FAILED';
      error: TransportError;
      fatal: boolean;
    }
  | { type: 'SYNC_STARTED' }
  | { type: 'TRANSPORT_OFFLINE'; error: TransportError | null }
  | {
      type: 'SELECT_PEER';
      peer: string;
      clearSearch?: boolean;
    }
  | { type: 'MESSAGES_LOADING'; peer: string; epoch: number; older: boolean }
  | {
      type: 'MESSAGES_LOADED';
      peer: string;
      items: MessageDto[];
      nextBeforeId: string | null;
      epoch: number;
      older: boolean;
    }
  | { type: 'MESSAGES_ERROR'; peer: string; epoch: number; message: string; older: boolean }
  | {
      type: 'INCOMING';
      revision: number;
      message: MessageDto;
      conversation: ConversationDto;
      autoSelect: boolean;
      clearSearch: boolean;
    }
  | { type: 'MESSAGE_UPDATED'; revision: number; message: MessageDto }
  | { type: 'CONVERSATION_UPDATED'; revision: number; conversation: ConversationDto }
  | { type: 'CONNECTION_CHANGED'; revision: number; connection: ConnectionSnapshot }
  | { type: 'SETTINGS_UPDATED'; revision?: number; preferences: Preferences }
  | { type: 'SEND_UPDATED'; revision?: number; job: JobView }
  | { type: 'READ_RESULT'; peer: string; unreadCount: number }
  | { type: 'SET_REVISION'; revision: number }
  | { type: 'SET_DRAFT'; peer: string; value: string }
  | { type: 'CLEAR_DRAFT_IF_MATCH'; peer: string; body: string }
  | { type: 'RESTORE_DRAFT_IF_EMPTY'; peer: string; body: string }
  | { type: 'SET_SEARCH_QUERY'; query: string }
  | { type: 'SEARCH_STARTED'; query: string }
  | { type: 'SEARCH_RESULTS'; query: string; peers: string[] }
  | { type: 'SEARCH_FAILED'; query: string; message: string };

export function mailboxReducer(state: MailboxState, action: MailboxAction): MailboxState {
  switch (action.type) {
    case 'SNAPSHOT_LOADED': {
      const snapshot = normalizeSnapshot(action.snapshot);
      const selectedPeer =
        action.selectedPeer && snapshot.conversations.some((c) => c.peer === action.selectedPeer)
          ? action.selectedPeer
          : null;
      const query = state.searchQuery;
      return {
        ...state,
        phase: 'ready',
        fatalError: null,
        transport: 'connected',
        transportError: null,
        syncing: false,
        snapshot,
        lastRevision: snapshot.revision,
        epoch: state.epoch + 1,
        selectedPeer,
        messagesByPeer: {},
        pages: {},
        jobs: {},
        // Drafts and the literal search box survive reconnect / resync.
        searchPeers: null,
        searchLoading: false,
        searchError: null,
        leftScrollNonce: state.leftScrollNonce + (selectedPeer ? 1 : 0),
        rightScrollNonce: state.rightScrollNonce + (selectedPeer ? 1 : 0),
        // Preserve the query text but ensure a fresh result set after resync.
        searchQuery: query,
      };
    }
    case 'SNAPSHOT_FAILED': {
      if (action.fatal) {
        return {
          ...state,
          phase: 'fatal',
          fatalError: action.error.message,
          transport: 'offline',
          transportError: action.error,
          syncing: false,
        };
      }
      return {
        ...state,
        phase: state.phase === 'fatal' ? 'fatal' : 'ready',
        transport: 'offline',
        transportError: action.error,
        syncing: false,
      };
    }
    case 'SYNC_STARTED': {
      if (state.phase === 'fatal') return state;
      return { ...state, syncing: true };
    }
    case 'TRANSPORT_OFFLINE': {
      if (state.phase === 'fatal') return state;
      return {
        ...state,
        phase: state.phase === 'booting' ? 'ready' : state.phase,
        transport: 'offline',
        transportError: action.error,
        syncing: false,
      };
    }
    case 'SELECT_PEER': {
      if (!state.snapshot?.conversations.some((c) => c.peer === action.peer)) return state;
      const clearSearch = action.clearSearch === true;
      const query = clearSearch ? '' : state.searchQuery;
      return {
        ...state,
        selectedPeer: action.peer,
        leftScrollNonce: state.leftScrollNonce + 1,
        rightScrollNonce: state.rightScrollNonce + 1,
        searchQuery: query,
        searchPeers: clearSearch ? null : state.searchPeers,
        searchLoading: false,
        searchError: clearSearch ? null : state.searchError,
      };
    }
    case 'MESSAGES_LOADING': {
      if (action.epoch !== state.epoch) return state;
      const page = state.pages[action.peer] ?? EMPTY_PAGE;
      return {
        ...state,
        pages: {
          ...state.pages,
          [action.peer]: action.older
            ? { ...page, loadingOlder: true }
            : { ...page, loading: true, error: null },
        },
      };
    }
    case 'MESSAGES_LOADED': {
      if (action.epoch !== state.epoch) return state;
      const existing = state.messagesByPeer[action.peer] ?? [];
      const merged = mergeMessages(existing, action.items);
      return {
        ...state,
        messagesByPeer: { ...state.messagesByPeer, [action.peer]: merged },
        pages: {
          ...state.pages,
          [action.peer]: {
            loaded: true,
            loading: false,
            loadingOlder: false,
            nextBeforeId: action.nextBeforeId,
            error: null,
          },
        },
        rightScrollNonce:
          !action.older && state.selectedPeer === action.peer
            ? state.rightScrollNonce + 1
            : state.rightScrollNonce,
      };
    }
    case 'MESSAGES_ERROR': {
      if (action.epoch !== state.epoch) return state;
      const page = state.pages[action.peer] ?? EMPTY_PAGE;
      return {
        ...state,
        pages: {
          ...state.pages,
          [action.peer]: action.older
            ? { ...page, loadingOlder: false, error: action.message }
            : { ...page, loading: false, error: action.message },
        },
      };
    }
    case 'INCOMING': {
      if (!state.snapshot) return state;
      const revision = Math.max(state.lastRevision, action.revision);
      const { message, conversation } = action;
      const existingConversation = state.snapshot.conversations.find(
        (item) => item.peer === conversation.peer,
      );
      const existingMessages = state.messagesByPeer[conversation.peer] ?? [];
      const duplicate =
        existingMessages.some((item) => item.id === message.id) ||
        existingConversation?.lastMessageId === message.id;
      if (duplicate) return { ...state, lastRevision: revision };

      const replaced = replaceConversation(state.snapshot, conversation);
      const snapshot: AppSnapshot = {
        ...replaced.snapshot,
        stats: {
          ...replaced.snapshot.stats,
          messages: replaced.snapshot.stats.messages + 1,
        },
      };
      const messages = mergeMessages(existingMessages, [message]);
      const autoSelect = action.autoSelect;
      const clearSearch = autoSelect && action.clearSearch;
      return {
        ...state,
        snapshot,
        lastRevision: revision,
        messagesByPeer: { ...state.messagesByPeer, [conversation.peer]: messages },
        selectedPeer: autoSelect ? conversation.peer : state.selectedPeer,
        leftScrollNonce: autoSelect ? state.leftScrollNonce + 1 : state.leftScrollNonce,
        rightScrollNonce:
          autoSelect || state.selectedPeer === conversation.peer
            ? state.rightScrollNonce + 1
            : state.rightScrollNonce,
        searchQuery: clearSearch ? '' : state.searchQuery,
        searchPeers: clearSearch ? null : state.searchPeers,
        searchLoading: clearSearch ? false : state.searchLoading,
        searchError: clearSearch ? null : state.searchError,
      };
    }
    case 'MESSAGE_UPDATED': {
      if (!state.snapshot) return state;
      const revision = Math.max(state.lastRevision, action.revision);
      const { message } = action;
      const existingMessages = state.messagesByPeer[message.peer];
      if (!existingMessages) return { ...state, lastRevision: revision };
      const existed = existingMessages.some((item) => item.id === message.id);
      const page = state.pages[message.peer];
      if (!existed && !page?.loaded) return { ...state, lastRevision: revision };
      const merged = mergeMessages(existingMessages, [message]);
      const appended = !existed;
      return {
        ...state,
        lastRevision: revision,
        snapshot: appended
          ? {
              ...state.snapshot,
              stats: { ...state.snapshot.stats, messages: state.snapshot.stats.messages + 1 },
            }
          : state.snapshot,
        messagesByPeer: { ...state.messagesByPeer, [message.peer]: merged },
        rightScrollNonce:
          appended && state.selectedPeer === message.peer
            ? state.rightScrollNonce + 1
            : state.rightScrollNonce,
      };
    }
    case 'CONVERSATION_UPDATED': {
      if (!state.snapshot) return state;
      const revision = Math.max(state.lastRevision, action.revision);
      const replaced = replaceConversation(state.snapshot, action.conversation);
      return { ...state, snapshot: replaced.snapshot, lastRevision: revision };
    }
    case 'CONNECTION_CHANGED': {
      if (!state.snapshot) return state;
      const revision = Math.max(state.lastRevision, action.revision);
      return {
        ...state,
        lastRevision: revision,
        snapshot: { ...state.snapshot, connection: action.connection },
      };
    }
    case 'SETTINGS_UPDATED': {
      if (!state.snapshot) return state;
      return {
        ...state,
        lastRevision:
          action.revision !== undefined
            ? Math.max(state.lastRevision, action.revision)
            : state.lastRevision,
        snapshot: { ...state.snapshot, preferences: action.preferences },
      };
    }
    case 'SEND_UPDATED': {
      if (!state.snapshot) return state;
      const revision =
        action.revision !== undefined
          ? Math.max(state.lastRevision, action.revision)
          : state.lastRevision;
      const job = action.job;
      const pending = new Set(state.snapshot.send.pendingJobIds);
      if (isTerminalJob(job.status)) pending.delete(job.requestId);
      else pending.add(job.requestId);
      return {
        ...state,
        lastRevision: revision,
        jobs: { ...state.jobs, [job.requestId]: job },
        snapshot: {
          ...state.snapshot,
          send: { ...state.snapshot.send, pendingJobIds: Array.from(pending) },
        },
      };
    }
    case 'READ_RESULT': {
      if (!state.snapshot) return state;
      const existing = state.snapshot.conversations.find((c) => c.peer === action.peer);
      if (!existing) return state;
      const replaced = replaceConversation(state.snapshot, {
        ...existing,
        unreadCount: Math.max(0, action.unreadCount),
      });
      return { ...state, snapshot: replaced.snapshot };
    }
    case 'SET_REVISION': {
      return { ...state, lastRevision: Math.max(state.lastRevision, action.revision) };
    }
    case 'SET_DRAFT': {
      return { ...state, drafts: { ...state.drafts, [action.peer]: action.value } };
    }
    case 'CLEAR_DRAFT_IF_MATCH': {
      const current = state.drafts[action.peer] ?? '';
      if (current !== action.body && current.trim() !== action.body) return state;
      return { ...state, drafts: { ...state.drafts, [action.peer]: '' } };
    }
    case 'RESTORE_DRAFT_IF_EMPTY': {
      const current = state.drafts[action.peer] ?? '';
      if (current.length > 0) return state;
      return { ...state, drafts: { ...state.drafts, [action.peer]: action.body } };
    }
    case 'SET_SEARCH_QUERY': {
      const query = action.query;
      if (query.trim().length === 0) {
        return {
          ...state,
          searchQuery: query,
          searchPeers: null,
          searchLoading: false,
          searchError: null,
        };
      }
      return { ...state, searchQuery: query, searchPeers: null, searchError: null };
    }
    case 'SEARCH_STARTED': {
      if (state.searchQuery !== action.query) return state;
      return { ...state, searchLoading: true, searchError: null };
    }
    case 'SEARCH_RESULTS': {
      if (state.searchQuery !== action.query) return state;
      return { ...state, searchPeers: action.peers, searchLoading: false, searchError: null };
    }
    case 'SEARCH_FAILED': {
      if (state.searchQuery !== action.query) return state;
      return { ...state, searchPeers: null, searchLoading: false, searchError: action.message };
    }
    default:
      return state;
  }
}
