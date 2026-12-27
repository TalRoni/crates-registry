// Smoke test for the websocket-driver override in package.json ("resolutions").
//
// Starts the react-scripts dev server for this app with webpack-dev-server's
// SockJS transport and completes a websocket round trip through it:
//   client (ws) -> sockjs -> faye-websocket -> websocket-driver -> and back.
// `yarn start` uses the `ws` transport by default, which never loads
// websocket-driver, so the SockJS transport is selected explicitly here.
//
// Run with `node scripts/dev-server-smoke.js` in frontend/.
'use strict';

process.env.NODE_ENV = 'development';
process.env.BABEL_ENV = 'development';

const assert = require('assert');
const webpack = require('webpack');
const WebpackDevServer = require('webpack-dev-server');
const WebSocket = require('ws');
const webpackConfig = require('react-scripts/config/webpack.config');
const devServerConfig = require('react-scripts/config/webpackDevServer.config');
const { resolutions } = require('../package.json');

const TIMEOUT_MS = 120000;

// Opens a SockJS websocket session and collects the decoded messages.
function connect(url) {
  const socket = new WebSocket(url);
  const messages = [];
  const waiters = [];
  const failed = new Promise((_, reject) => {
    socket.on('error', reject);
    socket.on('close', (code) => reject(new Error(`websocket closed early (${code})`)));
  });
  failed.catch(() => {});

  const check = () => {
    for (const waiter of [...waiters]) {
      if (messages.some(waiter.matches)) {
        waiters.splice(waiters.indexOf(waiter), 1);
        waiter.resolve();
      }
    }
  };
  socket.on('message', (data) => {
    const frame = data.toString();
    // SockJS framing: "o" open, "h" heartbeat, "a[...]" array of messages.
    if (frame === 'o') messages.push('o');
    else if (frame[0] === 'a') messages.push(...JSON.parse(frame.slice(1)));
    check();
  });

  return {
    socket,
    waitFor: (matches) =>
      Promise.race([
        failed,
        new Promise((resolve) => {
          waiters.push({ matches, resolve });
          check();
        }),
      ]),
  };
}

async function main() {
  const server = new WebpackDevServer(
    {
      ...devServerConfig(undefined, 'localhost'),
      host: '127.0.0.1',
      port: 'auto',
      open: false,
      webSocketServer: 'sockjs',
    },
    webpack(webpackConfig('development'))
  );
  await server.start();

  // The test is only meaningful if sockjs really runs on the pinned version.
  const driver = require.resolve('websocket-driver', {
    paths: [require.resolve('faye-websocket', { paths: [require.resolve('sockjs')] })],
  });
  assert(require.cache[driver], 'sockjs did not load websocket-driver');
  const { version } = require('websocket-driver/package.json');
  assert.strictEqual(version, resolutions['websocket-driver']);

  // Echo what the client sends, so that both directions are checked.
  server.webSocketServer.implementation.on('connection', (connection) => {
    connection.on('data', (message) => connection.write(`echo:${message}`));
  });

  const { port } = server.server.address();
  const { socket, waitFor } = connect(`ws://127.0.0.1:${port}/ws/000/smoke/websocket`);
  await waitFor((message) => message === 'o');

  // webpack-dev-server's own messages: the page's bundle compiled.
  await waitFor((message) => message.startsWith('{') && JSON.parse(message).type === 'hash');

  const small = 'ping ✓';
  socket.send(JSON.stringify([small]));
  await waitFor((message) => message === `echo:${small}`);

  // A message in two fragments, with 64-bit frame lengths.
  const large = 'x'.repeat(200000);
  const payload = JSON.stringify([large]);
  socket.send(payload.slice(0, 100000), { fin: false });
  socket.send(payload.slice(100000), { fin: true });
  await waitFor((message) => message === `echo:${large}`);

  const closed = new Promise((resolve) => socket.once('close', resolve));
  socket.close(1000);
  assert.strictEqual(await closed, 1000);

  await server.stop();
  console.log(`OK: websocket round trip through sockjs with websocket-driver ${version}`);
}

setTimeout(() => {
  console.error(`dev-server smoke test timed out after ${TIMEOUT_MS / 1000}s`);
  process.exit(1);
}, TIMEOUT_MS).unref();

main().then(
  () => process.exit(0),
  (error) => {
    console.error(error);
    process.exit(1);
  }
);
