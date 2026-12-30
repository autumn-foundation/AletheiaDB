/**
 * Starts a real `aletheia-daemon` with an in-memory database on a free port.
 *
 * `npm run test:live` builds the binary first. Set `ALETHEIA_DAEMON_BIN` to use
 * another one.
 */

import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { createServer, type AddressInfo } from 'node:net';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const API_KEY = 'ts-sdk-live-test-key';
const START_TIMEOUT_MS = 30_000;

/** A running daemon. */
export interface Daemon {
  baseUrl: string;
  apiKey: string;
  stop: () => Promise<void>;
}

function binaryPath(): string {
  const explicit = process.env['ALETHEIA_DAEMON_BIN'];
  if (explicit) return explicit;
  const repo = fileURLToPath(new URL('../../../', import.meta.url));
  const target = resolve(repo, process.env['CARGO_TARGET_DIR'] ?? 'target');
  const suffix = process.platform === 'win32' ? '.exe' : '';
  return resolve(target, 'debug', `aletheia-daemon${suffix}`);
}

async function freePort(): Promise<number> {
  const probe = createServer().listen(0, '127.0.0.1');
  await once(probe, 'listening');
  const { port } = probe.address() as AddressInfo;
  probe.close();
  await once(probe, 'close');
  return port;
}

/** Start a daemon and wait until it answers. */
export async function startDaemon(): Promise<Daemon> {
  const port = await freePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  // Settings of the developer's own daemon must not reach this one.
  const inherited = Object.entries(process.env).filter(
    ([name]) => !name.startsWith('ALETHEIA') && !name.startsWith('AUTUMN_'),
  );
  const child = spawn(binaryPath(), [], {
    env: {
      ...Object.fromEntries(inherited),
      ALETHEIADB_HOST: '127.0.0.1',
      ALETHEIADB_PORT: String(port),
      ALETHEIADB_BOOTSTRAP_ADMIN_KEY: API_KEY,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let log = '';
  let failure: string | undefined;
  child.stdout.on('data', (chunk: Buffer) => (log += chunk.toString()));
  child.stderr.on('data', (chunk: Buffer) => (log += chunk.toString()));
  child.on('error', (error) => (failure = error.message));
  child.on('exit', (code) => (failure ??= `exit code ${code}`));

  const stop = async (): Promise<void> => {
    if (failure !== undefined) return;
    const exited = once(child, 'exit');
    child.kill();
    await exited;
  };

  const deadline = Date.now() + START_TIMEOUT_MS;
  for (;;) {
    if (failure !== undefined) {
      throw new Error(`aletheia-daemon did not start (${failure}):\n${log}`);
    }
    const up = await fetch(`${baseUrl}/status`).then(
      () => true,
      () => false,
    );
    if (up) return { baseUrl, apiKey: API_KEY, stop };
    if (Date.now() > deadline) {
      await stop();
      throw new Error(`aletheia-daemon did not answer on ${baseUrl}:\n${log}`);
    }
    await new Promise((wake) => setTimeout(wake, 50));
  }
}
