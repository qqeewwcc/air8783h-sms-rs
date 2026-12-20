/**
 * Wire-facing contract shared with `crates/sms-core/src/{dto,ipc,send,model,connection}.rs`.
 *
 * The web UI never opens SQLite, serial ports, sockets or the Windows credential
 * store. Everything below crosses a replaceable `Bridge` whose production
 * implementation is supplied by the Tauri desktop shell.
 */

export const PROTOCOL_VERSION = 1 as const;

export type ConnectionState =
  | 'stopped'
  | 'locating'
  | 'connecting'
  | 'online'
  | 'degraded'
  | 'reconnecting'
  | 'fault';

export type ConnectionReason =
  | 'HEARTBEAT_TIMEOUT'
  | 'CHILD_EXITED'
  | 'END_OF_STREAM'
  | 'PORT_LOST'
  | 'PORT_BUSY'
  | 'ACCESS_DENIED'
  | 'SPAWN_FAILED'
  | 'CLI_MISSING'
  | 'CLI_INTEGRITY'
  | 'FIRMWARE_ERROR'
  | 'DB_CORRUPT'
  | 'INVALID_CONFIG';

export interface ConnectionSnapshot {
  state: ConnectionState;
  reason?: ConnectionReason | null;
  port: string | null;
  firmwareVersion: string | null;
  since: string | null;
  lastValidAt: string | null;
  lastError: string | null;
}

export interface Capabilities {
  smsReceive: boolean;
  smsTx: boolean;
  smsTxReason?: string | null;
  deliveryReport: boolean;
}

export interface SendState {
  maxUnicodeScalars: number;
  noticeVersion: number;
  pendingJobIds: string[];
}

export type DimLevel = 'none' | 'weak' | 'strong';
export type CloseAction = '' | 'minimize' | 'exit';

export interface WindowBounds {
  w: number;
  h: number;
  l: number;
  t: number;
}

export interface Preferences {
  background: string;
  dim: DimLevel;
  closeAction: CloseAction;
  window: WindowBounds | null;
}

export interface PreferencesPatch {
  background?: string;
  dim?: DimLevel;
  closeAction?: CloseAction;
  window?: WindowBounds;
}

export interface ConversationDto {
  peer: string;
  preview: string;
  lastMessageAt: string;
  lastMessageId: string;
  unreadCount: number;
}

export type Direction = 'in' | 'out';

export type MessageStatus =
  | 'received'
  | 'queued'
  | 'in_flight'
  | 'device_accepted'
  | 'submitted'
  | 'delivered'
  | 'partial_failed'
  | 'failed'
  | 'unknown';

export type JobStatus =
  | 'queued'
  | 'in_flight'
  | 'device_accepted'
  | 'submitted'
  | 'delivered'
  | 'partial_failed'
  | 'failed'
  | 'unknown';

export type PartStatus =
  | 'pending'
  | 'sent_to_device'
  | 'device_accepted'
  | 'submitted'
  | 'delivered'
  | 'failed'
  | 'unknown';

export interface MessageDto {
  id: string;
  /** Decimal string: SQLite row ids may exceed JS safe integers. */
  seq: string;
  peer: string;
  direction: Direction;
  body: string;
  occurredAt: string;
  receivedAt: string;
  status: MessageStatus;
  statusLabel?: string;
  jobRequestId?: string;
  readAt?: string | null;
  repaired?: boolean;
}

export interface SnapshotStats {
  conversations: number;
  messages: number;
  unread: number;
}

export interface AppSnapshot {
  schemaVersion: number;
  protocol: number;
  revision: number;
  instanceId: string;
  daemonVersion: string;
  serverTime: string;
  connection: ConnectionSnapshot;
  capabilities: Capabilities;
  send: SendState;
  stats: SnapshotStats;
  preferences: Preferences;
  conversations: ConversationDto[];
}

export interface MessagesListParams {
  peer: string;
  beforeId?: string;
  limit?: number;
}

export interface MessagesListResult {
  items: MessageDto[];
  nextBeforeId: string | null;
}

export interface MarkReadResult {
  peer: string;
  unreadCount: number;
  changed: boolean;
}

export interface ConversationsSearchResult {
  peers: string[];
}

export type SendChannel = 'usb_local';

export interface SendQuoteParams {
  peer: string;
  body: string;
}

export interface SendQuoteResult {
  quoteId: string;
  channel: SendChannel;
  parts: number;
  encoding?: 'gsm7' | 'ucs2';
  noticeVersion: number;
  noticeText: string;
  expiresAtMs: number;
  fingerprint: string;
}

export interface SendSubmitParams {
  requestId: string;
  quoteId: string;
  peer: string;
  body: string;
  confirmed: boolean;
}

export interface JobPartView {
  partNo: number;
  body: string;
  status: PartStatus;
  deviceMsgRef?: number | null;
  errorCode?: string | null;
  updatedAtMs: number;
}

export interface JobView {
  requestId: string;
  peer: string;
  body: string;
  channel: SendChannel;
  status: JobStatus;
  parts: JobPartView[];
  quotedParts: number;
  noticeVersion: number;
  errorCode?: string | null;
  messageId?: string | null;
  confirmedAtMs: number;
  createdAtMs: number;
  updatedAtMs: number;
}

export interface DiagnosticSnapshot {
  ignoredFrames: number;
  quarantinedFrames: number;
  repairedFrames: number;
  lastErrorCode?: string | null;
}

export interface MessageReceivedData {
  message: MessageDto;
  conversation: ConversationDto;
}

export interface MessageUpdatedData {
  message: MessageDto;
}

export interface ResyncRequiredData {
  reason: string;
}

/** Typed `data` payloads for the v1 daemon events we understand. */
export interface DaemonEventDataMap {
  'message.received': MessageReceivedData;
  'message.updated': MessageUpdatedData;
  'conversation.updated': ConversationDto;
  'connection.changed': ConnectionSnapshot;
  'send.updated': JobView;
  'settings.updated': Preferences;
  'diagnostic.changed': DiagnosticSnapshot;
  resync_required: ResyncRequiredData;
}

export type KnownDaemonEventName = keyof DaemonEventDataMap;

/** Raw notification envelope on the Tauri `daemon-event` channel. */
export interface DaemonEventEnvelope {
  v: number;
  event: string;
  revision: number;
  data: unknown;
}

export interface ParsedDaemonEvent {
  v: typeof PROTOCOL_VERSION;
  event: string;
  revision: number;
  data: unknown;
  known: boolean;
}

export interface RpcParams {
  'snapshot.get': Record<string, never>;
  'messages.list': MessagesListParams;
  'conversation.markRead': { peer: string; throughId?: string };
  'conversations.search': { query: string; limit?: number };
  'send.quote': SendQuoteParams;
  'send.submit': SendSubmitParams;
  'send.get': { requestId: string };
  'settings.update': { patch: PreferencesPatch };
  'system.shutdown': Record<string, never>;
}

export interface RpcResults {
  'snapshot.get': AppSnapshot;
  'messages.list': MessagesListResult;
  'conversation.markRead': MarkReadResult;
  'conversations.search': ConversationsSearchResult;
  'send.quote': SendQuoteResult;
  'send.submit': JobView;
  'send.get': JobView;
  'settings.update': Preferences;
  'system.shutdown': Record<string, never>;
}

export type RpcMethod = keyof RpcParams;

export interface RpcErrorShape {
  code: string;
  message: string;
  retryable?: boolean;
}

export interface TransportState {
  connected: boolean;
  error?: RpcErrorShape | null;
}

export interface DesktopState {
  autostart: boolean;
  autostartSupported: boolean;
  /**
   * Asset URL for an already-imported user wallpaper. Supplied only by the
   * trusted desktop shell; raw preference strings are never treated as URLs.
   */
  backgroundUrl?: string | null;
}

export interface WallpaperImportResult {
  background: string;
  url?: string | null;
  canceled?: boolean;
}

export interface ClipboardPort {
  writeText(text: string): Promise<void>;
}

export interface DesktopPort {
  getState(): Promise<DesktopState>;
  setAutostart(enabled: boolean): Promise<DesktopState>;
  importWallpaper(): Promise<WallpaperImportResult>;
  closeDecision(action: 'minimize' | 'exit', remember: boolean): Promise<void>;
}

/**
 * The single data boundary for the UI. Tests and the browser preview inject a
 * contract mock; the Tauri desktop shell injects invoke/listen-backed calls.
 */
export interface Bridge {
  readonly kind: 'tauri' | 'mock';
  /** Resolves once event subscriptions are registered (no-op for mocks). */
  ready(): Promise<void>;
  /** Release shell event subscriptions when the owning UI is torn down. */
  dispose?(): void;
  call<M extends RpcMethod>(method: M, params: RpcParams[M]): Promise<RpcResults[M]>;
  /** Subscribe to raw daemon notification envelopes (unknown shapes are ignored by UI). */
  onDaemonEvent(listener: (event: unknown) => void): () => void;
  /** Transport-level pipe availability, distinct from device `connection.state`. */
  onTransport(listener: (state: TransportState) => void): () => void;
  /** Tauri asks the webview to resolve an "ask every time" window close. */
  onCloseRequested(listener: () => void): () => void;
  readonly clipboard: ClipboardPort;
  readonly desktop: DesktopPort;
}

export interface BridgeOptions {
  /** Override "now" for deterministic previews/tests. */
  now?: () => number;
}
