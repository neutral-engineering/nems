// Starts dev/mock.ts as a child process on a loopback port of its own.
// Importing the mock would start its server in the test process, and it must
// stay one file that runs on plain node, so tests ask it over HTTP.
//
// The mock derives its base URL from the port it is given at startup (its art
// links and web_url name it), so it cannot bind port 0 and report back. A
// port is therefore picked here and the start is retried on another one when
// the mock says it lost the race for it to a parallel test worker.

import { spawn, type ChildProcess } from 'node:child_process';
import { createServer } from 'node:net';
import { fileURLToPath } from 'node:url';

const BANNER = 'mock nems api on';
const START_TIMEOUT_MS = 10_000;
const ATTEMPTS = 5;
/** Enough of the mock's stderr to explain a failure, no more. */
const LOG_KEEP = 8_000;

/** A port nothing listens on, found by asking the kernel. */
function freePort(): Promise<number> {
	return new Promise((resolve, reject) => {
		const probe = createServer();
		probe.once('error', reject);
		probe.listen(0, '127.0.0.1', () => {
			const address = probe.address();
			const port = typeof address === 'object' && address ? address.port : 0;
			probe.close(() => resolve(port));
		});
	});
}

export interface MockServer {
	base: string;
	/** Kills the mock and resolves once it has exited. */
	stop(): Promise<void>;
}

/** How one start ended: up, or down with the reason and whether to retry. */
type Started =
	| { kind: 'up'; server: MockServer }
	| { kind: 'lost_port' }
	| { kind: 'failed'; why: string };

function exited(mock: ChildProcess): Promise<void> {
	return new Promise((resolve) => {
		if (mock.exitCode !== null || mock.signalCode !== null) resolve();
		else mock.once('exit', () => resolve());
	});
}

async function startOn(port: number): Promise<Started> {
	const mock = spawn(
		process.execPath,
		[fileURLToPath(new URL('../dev/mock.ts', import.meta.url))],
		{
			env: { ...process.env, NEMS_MOCK_PORT: String(port) },
			stdio: ['ignore', 'pipe', 'pipe']
		}
	);
	// The mock logs every request to stderr: kept for the message of a failed
	// start, and dropped otherwise so a passing run stays quiet.
	let log = '';
	mock.stderr!.on('data', (chunk: Buffer) => {
		log = (log + chunk.toString()).slice(-LOG_KEEP);
	});
	let out = '';
	const outcome = await new Promise<'up' | 'down' | 'late'>((resolve) => {
		const timer = setTimeout(() => resolve('late'), START_TIMEOUT_MS);
		const done = (what: 'up' | 'down') => {
			clearTimeout(timer);
			mock.stdout!.off('data', onData);
			resolve(what);
		};
		// A banner can arrive split over chunks.
		const onData = (chunk: Buffer) => {
			out += chunk.toString();
			if (out.includes(BANNER)) done('up');
		};
		mock.stdout!.on('data', onData);
		mock.once('error', (e) => {
			log += String(e);
			done('down');
		});
		mock.once('exit', () => done('down'));
	});
	if (outcome === 'up') {
		// Later output is not read, but must not fill the pipe.
		mock.stdout!.resume();
		return {
			kind: 'up',
			server: {
				base: 'http://127.0.0.1:' + port,
				stop: async () => {
					mock.kill();
					await exited(mock);
				}
			}
		};
	}
	mock.kill();
	await exited(mock);
	if (outcome === 'late') {
		return {
			kind: 'failed',
			why: 'the mock printed no banner in ' + START_TIMEOUT_MS + ' ms\n' + log
		};
	}
	return log.includes('EADDRINUSE')
		? { kind: 'lost_port' }
		: { kind: 'failed', why: 'the mock exited before it listened\n' + log };
}

/** Resolves once the mock says it is listening. */
export async function startMock(): Promise<MockServer> {
	for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
		const started = await startOn(await freePort());
		switch (started.kind) {
			case 'up':
				return started.server;
			case 'failed':
				throw new Error(started.why);
			case 'lost_port':
				break;
		}
	}
	throw new Error('the mock lost the race for a port ' + ATTEMPTS + ' times');
}
