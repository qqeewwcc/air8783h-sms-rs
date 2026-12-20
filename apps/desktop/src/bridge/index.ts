import { createMockBridge } from './mock';
import { createTauriBridge, isTauriRuntime } from './tauri';
import type { Bridge } from './types';

export * from './types';
export * from './errors';
export { createMockBridge, MockBridge, DEMO_NOTIFICATION, mockTime } from './mock';
export type { MockBridgeOptions, MockIncomingInput, MockMessageSeed } from './mock';
export { createTauriBridge, isTauriRuntime } from './tauri';

/**
 * Pick the production Tauri bridge when running inside the desktop shell, or
 * the synthetic contract mock for `npm run dev` / a built dist preview.
 */
export function createRuntimeBridge(): Bridge {
  if (isTauriRuntime()) return createTauriBridge();
  return createMockBridge();
}
