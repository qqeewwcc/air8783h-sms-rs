import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { toBridgeError } from './errors';
import type {
  Bridge,
  ClipboardPort,
  DaemonEventEnvelope,
  DesktopPort,
  DesktopState,
  RpcMethod,
  RpcParams,
  RpcResults,
  TransportState,
  WallpaperImportResult,
} from './types';

export function isTauriRuntime(): boolean {
  if (typeof window === 'undefined') return false;
  const w = window as unknown as Record<string, unknown>;
  return '__TAURI_INTERNALS__' in w || '__TAURI__' in w;
}

function normalizeTransport(payload: unknown): TransportState | null {
  if (!payload || typeof payload !== 'object') return null;
  const value = payload as Record<string, unknown>;
  if (typeof value.connected !== 'boolean') return null;
  const error =
    value.error && typeof value.error === 'object'
      ? {
          code:
            typeof (value.error as Record<string, unknown>).code === 'string'
              ? ((value.error as Record<string, unknown>).code as string)
              : 'DAEMON_UNAVAILABLE',
          message:
            typeof (value.error as Record<string, unknown>).message === 'string'
              ? ((value.error as Record<string, unknown>).message as string)
              : '后台服务离线',
          retryable: Boolean((value.error as Record<string, unknown>).retryable),
        }
      : null;
  return { connected: value.connected, error };
}

/**
 * Production bridge injected by the Tauri shell. Only the named commands and
 * events frozen with the desktop team are invoked here:
 *
 * commands: daemon_call, clipboard_write, desktop_get_state,
 *           desktop_set_autostart, wallpaper_import, desktop_close_decision
 * events:   daemon-event, daemon-transport (optional), desktop-close-requested
 */
export function createTauriBridge(): Bridge {
  const daemonListeners = new Set<(event: unknown) => void>();
  const transportListeners = new Set<(state: TransportState) => void>();
  const closeListeners = new Set<() => void>();
  let disposed = false;
  const unlisteners: Array<() => void> = [];

  // Register before the first snapshot request. `ready()` awaits these calls so
  // events committed between snapshot creation and UI subscription are buffered
  // by the backend (or delivered to already-attached sets) rather than lost.
  const registration: Promise<void> = Promise.allSettled([
    listen<DaemonEventEnvelope>('daemon-event', (event) => {
      for (const listener of [...daemonListeners]) listener(event.payload);
    }),
    listen<unknown>('daemon-transport', (event) => {
      const state = normalizeTransport(event.payload);
      if (!state) return;
      for (const listener of [...transportListeners]) listener(state);
    }),
    listen<unknown>('desktop-close-requested', () => {
      for (const listener of [...closeListeners]) listener();
    }),
  ]).then((results) => {
    let firstError: unknown = null;
    for (const result of results) {
      if (result.status === 'fulfilled') unlisteners.push(result.value);
      else if (firstError === null) firstError = result.reason;
    }
    if (firstError !== null) {
      for (const unlisten of unlisteners.splice(0)) unlisten();
      console.error('[bridge] 无法注册 Tauri 事件监听', toBridgeError(firstError).message);
      throw firstError;
    }
    if (disposed) {
      for (const unlisten of unlisteners.splice(0)) unlisten();
    }
  });

  const clipboard: ClipboardPort = {
    async writeText(text: string): Promise<void> {
      try {
        await invoke('clipboard_write', { text });
      } catch (error) {
        throw toBridgeError(error);
      }
    },
  };

  const desktop: DesktopPort = {
    async getState(): Promise<DesktopState> {
      try {
        return await invoke<DesktopState>('desktop_get_state');
      } catch (error) {
        throw toBridgeError(error);
      }
    },
    async setAutostart(enabled: boolean): Promise<DesktopState> {
      try {
        return await invoke<DesktopState>('desktop_set_autostart', { enabled });
      } catch (error) {
        throw toBridgeError(error);
      }
    },
    async importWallpaper(): Promise<WallpaperImportResult> {
      try {
        return await invoke<WallpaperImportResult>('wallpaper_import');
      } catch (error) {
        throw toBridgeError(error);
      }
    },
    async closeDecision(action: 'minimize' | 'exit', remember: boolean): Promise<void> {
      try {
        await invoke('desktop_close_decision', { action, remember });
      } catch (error) {
        throw toBridgeError(error);
      }
    },
  };

  return {
    kind: 'tauri',
    ready: () => registration,
    dispose() {
      if (disposed) return;
      disposed = true;
      for (const unlisten of unlisteners.splice(0)) unlisten();
      daemonListeners.clear();
      transportListeners.clear();
      closeListeners.clear();
    },
    async call<M extends RpcMethod>(method: M, params: RpcParams[M]): Promise<RpcResults[M]> {
      try {
        return await invoke<RpcResults[M]>('daemon_call', { method, params });
      } catch (error) {
        throw toBridgeError(error);
      }
    },
    onDaemonEvent(listener) {
      daemonListeners.add(listener);
      return () => daemonListeners.delete(listener);
    },
    onTransport(listener) {
      transportListeners.add(listener);
      return () => transportListeners.delete(listener);
    },
    onCloseRequested(listener) {
      closeListeners.add(listener);
      return () => closeListeners.delete(listener);
    },
    clipboard,
    desktop,
  };
}
