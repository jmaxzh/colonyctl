// Must run before any Semi component renders (React 19 has no legacy render API).
import '@douyinfe/semi-ui-19/react19-adapter';
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { LocaleProvider } from '@douyinfe/semi-ui-19';
import en_US from '@douyinfe/semi-ui-19/lib/es/locale/source/en_US.js';
import App from './App';
import './theme.css';

const root = document.getElementById('root');
if (!root) throw new Error('Missing #root element');

createRoot(root).render(
  <StrictMode>
    <LocaleProvider locale={en_US}>
      <App />
    </LocaleProvider>
  </StrictMode>,
);
