// Must run before any Semi component renders (React 19 has no legacy render API).
import '@douyinfe/semi-ui-19/react19-adapter';
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { LocaleProvider } from '@douyinfe/semi-ui-19';
import en_US from '@douyinfe/semi-ui-19/lib/es/locale/source/en_US.js';
import App from './App';
import type { BoardApi } from './api/client';
import { httpApi } from './api/http';
import './theme.css';

/**
 * Mock mode (`pnpm dev`, `pnpm build:mock`) serves fixture data without a hub. The flag
 * is a build-time constant, so builds for the hub leave the mock and its fixtures out.
 */
async function loadApi(): Promise<BoardApi> {
  if (__COLONYCTL_MOCK__) return (await import('./api/mock')).mockApi;
  return httpApi;
}

const root = document.getElementById('root');
if (!root) throw new Error('Missing #root element');

void loadApi().then((api) => {
  createRoot(root).render(
    <StrictMode>
      <LocaleProvider locale={en_US}>
        <App api={api} />
      </LocaleProvider>
    </StrictMode>,
  );
});
