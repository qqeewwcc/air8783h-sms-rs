import type {
  ConnectionReason,
  ConnectionSnapshot,
  ConnectionState,
  DimLevel,
} from '../bridge/types';
import { formatClock } from './format';

export type StatusTone = 'good' | 'warn' | 'bad' | 'neutral' | 'offline';
export type PillState = ConnectionState | 'offline';

export interface ConnectionCopy {
  label: string;
  tone: StatusTone;
  footer: string;
  detail: string;
}

export const CONNECTION_LABEL: Record<ConnectionState, string> = {
  stopped: '已停止',
  locating: '等待接入',
  connecting: '连接中',
  online: '在线',
  degraded: '在线 · 心跳延迟',
  reconnecting: '重连中',
  fault: '异常',
};

export const CONNECTION_TONE: Record<ConnectionState, StatusTone> = {
  stopped: 'neutral',
  locating: 'warn',
  connecting: 'warn',
  online: 'good',
  degraded: 'warn',
  reconnecting: 'warn',
  fault: 'bad',
};

export const CONNECTION_REASON_TEXT: Record<ConnectionReason, string> = {
  HEARTBEAT_TIMEOUT: '心跳超时',
  CHILD_EXITED: '日志抓取进程退出',
  END_OF_STREAM: '日志流结束',
  PORT_LOST: '设备端口断开',
  PORT_BUSY: '串口被其他程序占用',
  ACCESS_DENIED: '串口访问被拒绝',
  SPAWN_FAILED: '日志抓取进程启动失败',
  CLI_MISSING: '缺少日志读取组件',
  CLI_INTEGRITY: '日志读取组件完整性校验失败',
  FIRMWARE_ERROR: '模组报告错误',
  DB_CORRUPT: '本地数据库损坏',
  INVALID_CONFIG: '配置无效',
};

export function reasonText(reason: string | null | undefined): string {
  if (!reason) return '';
  return CONNECTION_REASON_TEXT[reason as ConnectionReason] ?? reason;
}

/** Describe one of the seven device-link states truthfully. */
export function describeConnection(connection: ConnectionSnapshot): ConnectionCopy {
  const state = connection.state;
  const port = connection.port ? ` · ${connection.port}` : '';
  const fw = connection.firmwareVersion ? ` · 固件 ${connection.firmwareVersion}` : '';
  const error = connection.lastError?.trim();
  const detailParts = [CONNECTION_LABEL[state]];
  if (port) detailParts.push(port.trim());
  if (error) detailParts.push(error);

  let footer: string;
  switch (state) {
    case 'stopped':
      footer = '后台服务在线 · 短信采集已停止';
      break;
    case 'locating':
      footer = '正在发现 USB 短信设备…';
      break;
    case 'connecting':
      footer = `正在连接短信设备${port} · 等待模组心跳`;
      break;
    case 'online':
      footer = `已连接${port}${fw}`;
      break;
    case 'degraded': {
      const last = connection.lastValidAt
        ? `最近合法帧 ${formatClock(connection.lastValidAt)}`
        : '尚无合法帧';
      footer = `在线但心跳延迟${port} · ${last}`;
      break;
    }
    case 'reconnecting': {
      const why = reasonText(connection.reason);
      footer = `链路重连中${why ? ` · ${why}` : ''}`;
      break;
    }
    case 'fault': {
      const why = error || reasonText(connection.reason) || '原因未知';
      footer = `模组异常 · ${why}`;
      break;
    }
  }

  return {
    label: CONNECTION_LABEL[state],
    tone: CONNECTION_TONE[state],
    footer,
    detail: detailParts.join(' · '),
  };
}

export function describeOffline(errorMessage?: string | null): ConnectionCopy {
  const reason = errorMessage?.trim();
  return {
    label: '服务离线',
    tone: 'offline',
    footer: '后台服务离线 · 只读缓存 · 自动重连中',
    detail: reason ? `后台服务离线 · ${reason}` : '后台服务离线（daemon 命名管道不可达）',
  };
}

export interface WallpaperPreset {
  id: string;
  label: string;
  hint: string;
  className: string;
}

export const WALLPAPER_PRESETS: readonly WallpaperPreset[] = [
  {
    id: '',
    label: '深空纯色',
    hint: '无壁纸，纯深色底',
    className: 'wallpaper-none',
  },
  {
    id: 'aurora',
    label: '极光夜色',
    hint: '青绿与靛蓝的 CSS 渐变',
    className: 'wallpaper-aurora',
  },
  {
    id: 'dusk',
    label: '暮色山岚',
    hint: '暖橙余晖与深蓝夜幕',
    className: 'wallpaper-dusk',
  },
  {
    id: 'sage',
    label: '松林晨雾',
    hint: '墨绿与冷雾微光',
    className: 'wallpaper-sage',
  },
];

export function findWallpaperPreset(id: string): WallpaperPreset | undefined {
  return WALLPAPER_PRESETS.find((preset) => preset.id === id);
}

/** Only desktop-shell-provided local asset URLs may be used as images. */
export function isSafeWallpaperUrl(url: unknown): url is string {
  if (typeof url !== 'string' || url.length === 0) return false;
  return (
    url.startsWith('asset://localhost/') ||
    url.startsWith('http://asset.localhost/') ||
    url.startsWith('https://asset.localhost/') ||
    url.startsWith('data:image/')
  );
}

export const DIM_OPTIONS: ReadonlyArray<{ value: DimLevel; label: string; hint: string }> = [
  { value: 'none', label: '原图', hint: '不叠加遮罩' },
  { value: 'weak', label: '淡', hint: '轻遮罩，透出壁纸' },
  { value: 'strong', label: '浓', hint: '重遮罩，文字更清晰' },
];

export const CLOSE_ACTIONS: ReadonlyArray<{
  value: '' | 'minimize' | 'exit';
  label: string;
  hint: string;
}> = [
  { value: '', label: '每次询问', hint: '点关闭按钮时先弹出自绘对话框' },
  { value: 'minimize', label: '最小化到托盘', hint: '隐藏窗口，后台继续接收短信' },
  { value: 'exit', label: '直接退出', hint: '停止界面与后台采集并安全退出' },
];

export const DEFAULT_WINDOW = { w: 1120, h: 740, l: 0, t: 0 } as const;
export const MIN_WINDOW = { w: 900, h: 520 } as const;
export const MAX_WINDOW = { w: 4000, h: 3000 } as const;
