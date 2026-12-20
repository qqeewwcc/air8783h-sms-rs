import type { RpcErrorShape } from './types';

/** Error shape rejected by every bridge call, mirroring sms-core's RpcError. */
export class BridgeError extends Error {
  readonly code: string;
  readonly retryable: boolean;

  constructor(code: string, message: string, retryable = false) {
    super(message);
    this.name = 'BridgeError';
    this.code = code;
    this.retryable = retryable;
  }
}

export function isDaemonUnavailable(error: unknown): boolean {
  return error instanceof BridgeError && error.code === 'DAEMON_UNAVAILABLE';
}

export function isBridgeError(error: unknown): error is BridgeError {
  return error instanceof BridgeError;
}

/**
 * Normalize whatever a Tauri command throws into a BridgeError. Tauri may
 * reject with a plain object, an Error, or a JSON string depending on how the
 * Rust command serializes its error, so all three shapes are accepted.
 */
export function toBridgeError(raw: unknown): BridgeError {
  if (raw instanceof BridgeError) return raw;

  let candidate: unknown = raw;
  if (typeof candidate === 'string') {
    const trimmed = candidate.trim();
    if (trimmed.startsWith('{')) {
      try {
        candidate = JSON.parse(trimmed) as unknown;
      } catch {
        // Plain text rejection; fall through.
      }
    }
  }

  if (candidate && typeof candidate === 'object') {
    const value = candidate as Record<string, unknown>;
    const nested =
      value.error && typeof value.error === 'object'
        ? (value.error as Record<string, unknown>)
        : value;
    const code = typeof nested.code === 'string' ? nested.code : null;
    const message =
      typeof nested.message === 'string'
        ? nested.message
        : typeof value.message === 'string'
          ? value.message
          : typeof raw === 'string'
            ? raw
            : '桌面桥调用失败';
    if (code) {
      return new BridgeError(code, message, Boolean(nested.retryable));
    }
    if (message) {
      return new BridgeError('BRIDGE_ERROR', message, Boolean(nested.retryable));
    }
  }

  return new BridgeError('BRIDGE_ERROR', typeof raw === 'string' ? raw : '桌面桥调用失败');
}

const ERROR_TEXT: Record<string, string> = {
  BAD_FRAME: '消息帧无效',
  BAD_REQUEST: '请求无效',
  PROTOCOL_INCOMPATIBLE: '后台服务协议版本不兼容',
  NOT_AUTHENTICATED: '尚未完成后台服务握手',
  UNKNOWN_METHOD: '后台服务不支持此操作',
  INVALID_ARGUMENT: '参数无效',
  NOT_FOUND: '找不到对应记录',
  REQUEST_ID_CONFLICT: '请求编号冲突，请重新发起',
  QUOTE_EXPIRED: '报价已过期，请重新获取报价并确认',
  QUOTE_MISMATCH: '收件人、正文或报价信息已变化，请重新获取报价',
  CONFIRMATION_REQUIRED: '需要再次确认费用后才能发送',
  SEND_UNAVAILABLE_FIRMWARE: '当前固件未启用本地发送桥',
  RATE_LIMITED: '操作过于频繁，请稍后再试',
  INTERNAL: '后台服务内部错误',
  DAEMON_UNAVAILABLE: '后台服务离线',
  BRIDGE_ERROR: '桌面桥调用失败',
};

export function rpcErrorText(error: unknown, fallback = '操作失败'): string {
  const bridgeError = toBridgeError(error);
  const known = ERROR_TEXT[bridgeError.code];
  if (known) {
    return bridgeError.message && bridgeError.message !== known
      ? `${known}（${bridgeError.message}）`
      : known;
  }
  return bridgeError.message || fallback;
}

export function rpcErrorCode(error: unknown): string {
  return toBridgeError(error).code;
}

export function toRpcErrorShape(error: unknown): RpcErrorShape {
  const bridgeError = toBridgeError(error);
  return {
    code: bridgeError.code,
    message: bridgeError.message,
    retryable: bridgeError.retryable,
  };
}

/** Parse the raw notification envelope; return null for unknown protocol majors. */
export function parseDaemonEvent(raw: unknown, knownNames: ReadonlySet<string>): {
  v: 1;
  event: string;
  revision: number;
  data: unknown;
  known: boolean;
} | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  if (value.v !== 1) return null;
  if (typeof value.event !== 'string' || value.event.length === 0) return null;
  if (
    typeof value.revision !== 'number' ||
    !Number.isFinite(value.revision) ||
    value.revision <= 0
  ) {
    return null;
  }
  return {
    v: 1,
    event: value.event,
    revision: value.revision,
    data: value.data,
    known: knownNames.has(value.event),
  };
}
