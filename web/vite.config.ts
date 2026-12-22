import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  build: {
    // Semi Design is large; the drawer (Markdown + log) is split into its own chunk.
    chunkSizeWarningLimit: 1200,
  },
});
