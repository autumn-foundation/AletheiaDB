import { defineConfig } from 'vitest/config';

// Tests that call a real `aletheia-daemon`: `npm run test:live`.
export default defineConfig({
  test: {
    environment: 'node',
    include: ['test-live/**/*.test.ts'],
  },
});
