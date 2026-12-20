import react from '@vitejs/plugin-react';
import { defineConfig } from 'vitest/config';

// Relative base keeps the offline bundle loadable from Tauri's custom protocol.
export default defineConfig({
  base: './',
  plugins: [react()],
  clearScreen: false,
  server: {
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
  },
  build: {
    target: 'es2022',
    outDir: 'dist',
    emptyOutDir: true,
    sourcemap: false,
  },
  test: {
    environment: 'jsdom',
    setupFiles: ['./src/test/setup.ts'],
    css: true,
    include: ['src/**/*.test.{ts,tsx}'],
    testTimeout: 15_000,
  },
});
