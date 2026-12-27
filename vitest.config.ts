
import { cpus } from 'node:os';
import { defineConfig } from 'vitest/config';

const envWorkers = Number.parseInt(process.env.VITEST_MAX_WORKERS || process.env.COMPUTE_LEASE_CORES || '', 10);
const maxWorkers =
  Number.isFinite(envWorkers) && envWorkers > 0 ? envWorkers : Math.min(4, Math.max(2, Math.floor(cpus().length / 2)));

export default defineConfig({
  test: {
    globals: true,
    environment: 'node',
    maxWorkers,
    include: ['src/**/*.test.ts', 'src/**/*.spec.ts'],
    setupFiles: ['src/__tests__/setupTests.ts'],
    coverage: {
      provider: 'v8',
      include: ['src/**/*.ts'],
      exclude: ['src/**/*.d.ts', 'src/__tests__/**'],
    },
    exclude: ['**/node_modules/**', '**/dist/**', '**/cypress/**', '**/.{idea,git,cache,output,temp}/**'],
  },
});
