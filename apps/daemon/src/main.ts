import os from 'node:os';

import { buildRuntimeProfile } from '@miumiu/runtime-core';
import { writeServiceState } from '@miumiu/service';

const profile = buildRuntimeProfile(os.homedir());

writeServiceState(profile.pidPath, {
  pid: process.pid,
  status: 'running',
  startedAt: new Date().toISOString(),
});

console.log('daemon ready');

const heartbeat = setInterval(() => {
  // Keep the MVP daemon process alive until it is explicitly stopped.
}, 1_000);

function stopDaemon(signal: NodeJS.Signals): void {
  clearInterval(heartbeat);
  writeServiceState(profile.pidPath, {
    pid: process.pid,
    status: 'stopped',
    startedAt: new Date().toISOString(),
  });
  process.exit(signal === 'SIGTERM' ? 0 : 130);
}

process.on('SIGINT', () => {
  stopDaemon('SIGINT');
});

process.on('SIGTERM', () => {
  stopDaemon('SIGTERM');
});
