/// <reference types="vitest/config" />
import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import type { ProxyOptions } from 'vite';

/**
 * Modes:
 * - `pnpm dev` (mode `development`): fixture data, no hub needed.
 * - `pnpm dev:hub` (mode `hub`): the live board against a running hub, through the proxy below.
 * - `pnpm build` (mode `production`): the board the hub embeds; the mock is left out.
 * - `pnpm build:mock` (mode `mock`): a static build with fixture data, for screenshots.
 */
export default defineConfig(({ command, mode }) => {
  const mock = command === 'serve' ? mode !== 'hub' && mode !== 'production' : mode === 'mock';
  const hub = process.env.COLONYCTL_API ?? 'http://127.0.0.1:7600';
  // The hub accepts only its own Host and Origin (api.md §2), so the proxy presents both as the hub's.
  const toHub: ProxyOptions = {
    target: hub,
    changeOrigin: true,
    configure: (proxy) => {
      proxy.on('proxyReq', (proxyReq) => {
        if (proxyReq.getHeader('origin') !== undefined) proxyReq.setHeader('origin', new URL(hub).origin);
      });
    },
  };
  const proxy = { '/api': toHub, '/board': toHub };
  return {
    plugins: [react()],
    define: { __COLONYCTL_MOCK__: JSON.stringify(mock) },
    server: { proxy },
    preview: { proxy },
    build: {
      // Semi Design is large; the drawer (Markdown + log) is split into its own chunk.
      chunkSizeWarningLimit: 1200,
    },
    test: {
      environment: 'node',
      include: ['src/**/*.test.ts'],
    },
  };
});
