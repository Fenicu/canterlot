// Минимальный собеседник для двух потоков worker.v1. Только в cli-fixture-poll.sh.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createSecureServer } from 'node:http2';
import { createServer } from 'node:https';
import { networkInterfaces } from 'node:os';

const record = (event, fields = {}) => console.log(JSON.stringify({ event, ...fields }));
const [scenario, origin, target] = process.argv.slice(2);
const account = scenario === 'overlap' ? 'beta' : 'owner';
const harness = scenario === 'overlap' ? 'opencode' : scenario;
const address = target === 'local' ? account : 'beta';
assert.ok(['report', 'poll'].includes(origin));
assert.ok(['local', 'beta'].includes(target));
assert.ok(['pi', 'opencode'].includes(harness));
assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.ok(networkInterfaces().lo.every(ip => ip.internal));
assert.equal(process.cwd(), '/work');
const sha256 = createHash('sha256').update(readFileSync('/worker')).digest('hex');
assert.equal(sha256, 'c7401c84f3c23f85a865ccd71e2682864b7f8ab5b900c218a4e0a68944b13d07');
assert.equal(execFileSync('/worker', ['--version'], {encoding: 'utf8'}).trim(), 'canterlot-worker 1.78.1');
record('isolated', { interfaces: ['lo'], sha256, harness, account, origin, target });

// Одноразовый корень доверия известен лишь процессам этого запуска.
process.umask(0o077);
process.env.OPENSSL_CONF = '/dev/null';
const openssl = (...args) => execFileSync('openssl', args, { stdio: 'ignore' });
openssl('req', '-new', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
  '-subj', '/CN=Fixture', '-addext', 'basicConstraints=critical,CA:TRUE', '-keyout', 'root.key', '-out', 'root.crt');
openssl('req', '-new', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=localhost', '-keyout', 'server.key', '-out', 'server.csr');
writeFileSync('extensions', 'subjectAltName=IP:127.0.0.1,DNS:opencode.ai\n');
openssl('x509', '-req', '-in', 'server.csr', '-CA', 'root.crt', '-CAkey', 'root.key', '-days', '1',
  '-extfile', 'extensions', '-out', 'server.crt');
const tls = { key: readFileSync('server.key'), cert: readFileSync('server.crt') };
const loopback = '127.0.0.1';
const synthetic = randomUUID();
const percents = [13, 27, 49];
let calls = 0;
const provider = createServer(tls, (req, res) => {
  assert.equal(req.socket.remoteAddress, loopback);
  assert.equal(req.method, 'GET');
  assert.equal(req.url, '/inference/go/v1/usage');
  assert.equal(req.headers.host, 'opencode.ai');
  assert.ok(req.headers.authorization === `Bearer ${synthetic}`);
  assert.equal(++calls, 1);
  record('receiver', { path: req.url, count: calls, harness });
  const resetsAt = new Date(Date.now() + 3600000).toISOString();
  const usage = Object.fromEntries(['rolling', 'weekly', 'monthly'].map((window, i) =>
    [window, { status: 'ok', percent: percents[i], resetsAt }]));
  res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({ usage }));
});
provider.listen(443, loopback);
await once(provider, 'listening');

// Только используемые поля protobuf (varint и length-delimited). Неизвестный
// формат, обрыв и отсутствие согласования не превращаются в отрицательный тест.
function varint(value) {
  const bytes = [];
  while (value >= 128) {
    bytes.push((value & 127) | 128);
    value = Math.floor(value / 128);
  }
  return Buffer.from([...bytes, value]);
}
function field(tag, value) {
  if (typeof value === 'number') return Buffer.concat([varint(tag * 8), varint(value)]);
  const data = Buffer.from(value);
  return Buffer.concat([varint(tag * 8 + 2), varint(data.length), data]);
}
function values(buf, tag) {
  let pos = 0;
  function read() {
    let n = 0;
    for (let k = 0; k < 10; k++) {
      const b = buf.readUInt8(pos++);
      n += (b & 127) * 128 ** k;
      if (b < 128) return n;
    }
    throw Error('bad varint');
  }
  const out = [];
  while (pos < buf.length) {
    const key = read();
    let value;
    if ((key & 7) === 0) value = read();
    else {
      assert.equal(key & 7, 2);
      const length = read();
      assert.ok(pos + length <= buf.length);
      value = buf.subarray(pos, pos + length);
      pos += length;
    }
    if (key >> 3 === tag) out.push(value);
  }
  return out;
}
function send(stream, tag, body) {
  const msg = field(tag, body);
  const header = Buffer.alloc(5);
  header.writeUInt32BE(msg.length, 1);
  stream.write(Buffer.concat([header, msg]));
}

const hub = createSecureServer(tls);
hub.listen(0, loopback);
await once(hub, 'listening');
const generation = randomUUID();
mkdirSync('/work/data');
writeFileSync('worker.toml', `hub_url = "https://127.0.0.1:${hub.address().port}"
ca_cert = "/work/root.crt"
token_file = "/work/fixture-token"
machine_id = "${randomUUID()}"
installation_id = "${randomUUID()}"
restore_generation = "${generation}"
data_dir = "/work/data"
${harness === 'pi' ? '' : `[opencode]
account = "${account}"
executable = "/absent"`}
[secrets]
base_dir = "/tmp/synthetic"
`);
writeFileSync('fixture-token', randomUUID());
const config = ['--config', '/work/worker.toml'];
const profile = JSON.parse(execFileSync('/worker', ['go', 'create', ...config, '--account', 'beta',
  '--harness', harness, '--confirm-extra-usage-off', '--confirm-distinct-quota'], { input: synthetic }));
assert.equal(profile.account, 'beta');
const caps = ['pilot_v1', 'go_usage_poll_v1', 'go_legacy_suppression_v1', 'go_declarations_v1'];
let control, poll, reported, declared, sent, injected, protocolError, replacement;
function request() {
  send(control, 28, Buffer.concat(poll.map((value, i) => field(i + 1, value))));
  record('sent', { account: poll[0], attempt: poll[3] });
}
// Эмуляция двух точек рассылки, не запуск логики выбора получателя хабом.
// За снимком в том же потоке — безопасная проверка несуществующей пары.
function snapshot() {
  assert.ok(!injected);
  injected = true;
  record('snapshot', { origin, address });
  send(control, 6, Buffer.concat([field(1, 'opencode'), field(4, address)]));
  poll = ['absent', randomUUID(), randomUUID(), 2, generation, poll[5]];
  request();
}
const result = Promise.withResolvers();
function receive(stream, path, message) {
  const [hello] = values(message, 1);
  if (hello) {
    const [connection] = values(hello, 7);
    assert.equal(values(hello, 3)[0].toString(), generation);
    const offered = values(hello, 6).map(v => v.toString());
    assert.ok(caps.every(cap => offered.includes(cap)));
    record('hello', { path, caps });
    const accepted = Buffer.concat([field(1, generation), ...caps.map(cap => field(3, cap))]);
    if (path.endsWith('/Control')) {
      if (control) {
        assert.ok(injected && address !== account && !replacement);
        assert.notDeepEqual(connection, poll[5]);
        replacement = true;
        reported = declared = sent = false;
        poll = ['absent', randomUUID(), randomUUID(), 3, generation, connection];
        record('replacement.control');
      } else {
        poll = [profile.account, profile.profile_id, profile.binding_revision, 1, generation, connection];
      }
      control = stream;
    } else {
      assert.ok(path.endsWith('/Data'));
      assert.deepEqual(connection, poll[5]);
    }
    send(stream, 1, field(1, accepted));
  } else if (stream === control) {
    const [report] = values(message, 5);
    const [legacy] = values(message, 31);
    if (report) {
      const [declarations] = values(report, 14);
      if (declarations && values(declarations, 2).some(source =>
          values(source, 1)[0].toString() === profile.account &&
          values(source, 2)[0].toString() === profile.profile_id &&
          values(source, 3)[0].toString() === profile.binding_revision)) {
        reported = true;
        record('machine.report', { source: profile.account });
      }
    }
    if (legacy) {
      assert.equal(values(legacy, 1)[0].toString(), account);
      declared = true;
      record('legacy', { account });
    }
    if (!sent && reported && declared) {
      sent = true;
      if (replacement || origin === 'poll') request();
      else snapshot();
    }
    const [reply] = values(message, 29);
    if (!reply) return;
    for (const [i, expected] of poll.entries()) {
      const [actual] = values(reply, i + 1);
      assert.deepEqual(typeof expected === 'string' ? actual.toString() : actual, expected);
    }
    const [failure] = values(reply, 8);
    if (injected) {
      assert.equal(Boolean(replacement), address !== account);
      assert.equal(values(failure, 1)[0], 5);
      record('stream.live', { probe: 'profile_not_found' });
      return result.resolve();
    }
    if (failure) throw Error(`poll failure: ${values(failure, 1)[0]}`);
    const [success] = values(reply, 7);
    const observed = [2, 3, 4].map(tag => values(values(success, tag)[0], 2)[0]);
    assert.deepEqual(observed, percents);
    assert.equal(calls, 1);
    record('poll.result', { matched: true, observed });
    snapshot();
  }
}
hub.on('stream', (stream, headers) => {
  stream.respond({ ':status': 200, 'content-type': 'application/grpc' });
  let pending = Buffer.alloc(0);
  stream.on('data', chunk => {
    pending = Buffer.concat([pending, chunk]);
    while (pending.length >= 5) {
      assert.equal(pending[0], 0);
      const end = 5 + pending.readUInt32BE(1);
      if (pending.length < end) break;
      receive(stream, headers[':path'], pending.subarray(5, end));
      pending = pending.subarray(end);
    }
  });
});
const child = spawn('/worker', ['run', ...config], {
  env: { HOME: '/profile', PATH: '/usr/bin', SSL_CERT_FILE: '/work/root.crt' },
  stdio: ['ignore', 'ignore', 'pipe'],
});
child.stderr.setEncoding('utf8');
let log = '';
child.stderr.on('data', chunk => {
  log = (log + chunk).slice(-4096);
  if (!protocolError && log.includes('error_kind=Protocol')) {
    assert.ok(injected && address !== account);
    protocolError = true;
    record('worker.protocol_error');
  }
});
const exited = once(child, 'exit');
const limit = setTimeout(() => result.reject(Error('no correlated poll result')), 12000);
try {
  await Promise.race([result.promise, exited.then(() => {throw Error('early worker exit')})]);
} finally {
  clearTimeout(limit);
  child.kill('SIGTERM');
  const status = await exited;
  record('exit', { status, calls });
  assert.deepEqual(status, [0, null]);
  assert.equal(calls, origin === 'poll' ? 1 : 0);
  assert.equal(Boolean(protocolError), address !== account);
  hub.close();
  provider.close();
}
