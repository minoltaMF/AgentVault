// Paired WebUI benchmarks. Generates only synthetic Cursor stores in a temporary directory.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, realpath, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { DatabaseSync } from 'node:sqlite';
import { latencyStatistics } from './benchmark-statistics.mjs';

const options = Object.fromEntries(Array.from({ length: (process.argv.length - 2) / 2 }, (_, i) => {
  const flag = process.argv[2 + i * 2];
  const value = process.argv[3 + i * 2];
  assert(['--baseline', '--candidate', '--dist', '--output', '--rounds', '--messages', '--text-bytes'].includes(flag) && value, `Invalid argument: ${flag}`);
  return [flag.slice(2), value];
}));
assert(process.argv.length % 2 === 0 && options.baseline && options.output, 'Use --baseline <binary> --output <new JSON> [--candidate <binary>]');
const rounds = Number(options.rounds ?? 7);
const messages = Number(options.messages ?? 12000);
const textBytes = Number(options['text-bytes'] ?? 1024);
assert(Number.isSafeInteger(rounds) && rounds >= 5);
assert(Number.isSafeInteger(messages) && messages >= 2400);
assert(Number.isSafeInteger(textBytes) && textBytes >= 32);
const pageSize = 200;
const offsets = Array.from({ length: 10 }, (_, i) => (i + 1) * pageSize);
const deepOffset = (Math.floor(messages / pageSize) - 1) * pageSize;
const dist = resolve(options.dist ?? 'dist');
const temp = await realpath(tmpdir());
const root = await mkdtemp(join(temp, 'agentvault-cursor-preview-'));

function conversationText(index) {
  return `Synthetic message ${index}. `.padEnd(textBytes, 'x');
}

function populate(path, build) {
  const writer = new DatabaseSync(path);
  try {
    writer.exec('PRAGMA journal_mode=WAL; BEGIN;');
    build(writer);
    writer.exec('COMMIT; PRAGMA wal_checkpoint(TRUNCATE);');
  } finally {
    writer.close();
  }
}

async function fixtures() {
  const composerDb = join(root, 'globalStorage', 'state.vscdb');
  const agentDir = join(root, 'chats', 'synthetic-agent');
  const agentDb = join(agentDir, 'store.db');
  await mkdir(join(root, 'globalStorage'), { recursive: true });
  await mkdir(agentDir, { recursive: true });
  populate(composerDb, db => {
    db.exec('CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);');
    const insert = db.prepare('INSERT INTO cursorDiskKV VALUES (?, ?)');
    const headers = Array.from({ length: messages }, (_, index) => {
      const bubbleId = String(index);
      const type = index % 2 === 0 ? 1 : 2;
      const text = conversationText(index);
      const createdAt = new Date(1700000000000 + index * 1000).toISOString();
      const bubble = {
        bubbleId, type, text, createdAt,
        ...(index % 50 === 1 ? { thinking: { text: 'Synthetic reasoning' } } : {}),
      };
      const raw = JSON.stringify(bubble);
      insert.run(`bubbleId:synthetic-composer:${bubbleId}`, index % 3 === 0 ? Buffer.from(raw) : raw);
      return { bubbleId, type, createdAt, text: text.slice(0, 60) };
    });
    insert.run('composerData:synthetic-composer', JSON.stringify({ fullConversationHeadersOnly: headers }));
  });
  populate(agentDb, db => {
    db.exec('CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB); CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);');
    const insert = db.prepare('INSERT INTO blobs VALUES (?, ?)');
    const rootBlob = Buffer.alloc(messages * 34);
    for (let index = 0; index < messages; index += 1) {
      const id = Buffer.alloc(32);
      id.writeBigUInt64LE(BigInt(index + 1));
      rootBlob[index * 34] = 10;
      rootBlob[index * 34 + 1] = id.length;
      id.copy(rootBlob, index * 34 + 2);
      const role = index % 2 === 0 ? 'user' : 'assistant';
      insert.run(id.toString('hex'), Buffer.from(JSON.stringify({ role, content: conversationText(index) })));
    }
    const rootId = 'ff'.repeat(32);
    insert.run(rootId, rootBlob);
    const header = { agentId: 'synthetic-agent', latestRootBlobId: rootId };
    db.prepare('INSERT INTO meta VALUES (?, ?)').run('0', Buffer.from(JSON.stringify(header)).toString('hex'));
  });
  return [
    { store: 'composer', path: composerDb, session: 'synthetic-composer', bytes: (await stat(composerDb)).size },
    { store: 'agent', path: agentDir, session: 'synthetic-agent', bytes: (await stat(agentDb)).size },
  ];
}

async function withServer(binary, measure) {
  const child = spawn(resolve(binary), ['--provider', 'cursor', 'webui', '--host', '127.0.0.1', '--port', '0'], {
    cwd: root,
    env: { ...process.env, CC_SESSIONS_WEBUI_DIST: dist, CC_SESSIONS_WEBUI_SETTINGS: join(root, 'settings.json') },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });
  const closed = new Promise(resolveClose => child.once('close', resolveClose));
  let stdout = '';
  let stderr = '';
  child.stderr.setEncoding('utf8').on('data', chunk => { stderr = (stderr + chunk).slice(-2000); });
  try {
    const base = await new Promise((resolveBase, reject) => {
      const timer = setTimeout(() => reject(Error('Timed out starting synthetic WebUI')), 15000);
      child.once('error', error => { clearTimeout(timer); reject(error); });
      child.once('exit', code => { clearTimeout(timer); reject(Error(`Synthetic WebUI exited ${code}: ${stderr}`)); });
      child.stdout.setEncoding('utf8').on('data', chunk => {
        stdout = (stdout + chunk).slice(-4000);
        const listen = stdout.match(/监听地址: (127\.0\.0\.1:\d+)\r?\n/);
        if (listen) { clearTimeout(timer); resolveBase(`http://${listen[1]}`); }
      });
    });
    const html = await (await fetch(base, { signal: AbortSignal.timeout(10000), redirect: 'error' })).text();
    const bootstrap = html.match(/window\.__CC_SESSIONS_WEBUI__ = (\{.*?\});/);
    assert(bootstrap, 'Synthetic WebUI bootstrap missing');
    const { apiToken } = JSON.parse(bootstrap[1]);
    assert(apiToken, 'Synthetic WebUI token missing');
    await measure(async (command, args) => {
      const start = performance.now();
      const response = await fetch(`${base}/api/invoke/${command}`, {
        method: 'POST', redirect: 'error', signal: AbortSignal.timeout(30000),
        headers: { 'Content-Type': 'application/json', 'X-CC-Sessions-Webui-Token': apiToken },
        body: JSON.stringify(args),
      });
      const body = await response.text();
      const ms = performance.now() - start;
      assert(response.ok, `Synthetic WebUI HTTP ${response.status}: ${body.slice(0, 200)}`);
      return { value: JSON.parse(body), ms };
    });
  } finally {
    child.kill();
    await closed;
  }
}

try {
  await writeFile(join(root, 'settings.json'), JSON.stringify({
    codex_dir: join(root, 'empty-codex'), claude_dir: join(root, 'empty-claude'),
    opencode_dir: join(root, 'empty-opencode'), cursor_dir: root, cursor_agent_dir: root,
    backup_dir: join(root, 'backups'),
  }));
  const stores = await fixtures();
  const targets = [{ label: 'baseline', binary: options.baseline }];
  if (options.candidate) targets.push({ label: 'candidate', binary: options.candidate });
  const versions = {};
  const expected = new Map();
  const samples = [];
  for (let round = 0; round < rounds; round += 1) {
    for (const fixture of stores) {
      for (const { label, binary } of round % 2 ? [...targets].reverse() : targets) {
        await withServer(binary, async invoke => {
          versions[label] = (await invoke('app_version', {})).value;
          const { store, path, session } = fixture;
          const rolloutPath = `cursor:${Buffer.from(JSON.stringify({ store, path, session })).toString('base64url')}`;
          const args = { provider: 'cursor', rolloutPath };
          let expectedRevision;
          const check = (phase, result) => {
            assert.equal(typeof result.value.revision, 'string');
            expectedRevision ??= result.value.revision;
            assert.equal(result.value.revision, expectedRevision);
            const digest = createHash('sha256').update(JSON.stringify(result.value.data)).digest('hex');
            const key = `${store}:${phase}`;
            const signature = { digest, revision: result.value.revision };
            if (!expected.has(key)) expected.set(key, signature);
            assert.deepEqual(signature, expected.get(key), `Changed projection or revision at ${key}`);
            samples.push({ round: round + 1, label, store, phase, ms: result.ms, digest });
          };
          const page = async (phase, offset) => {
            const result = await invoke('preview_session_range_guarded', { ...args, expectedRevision, offset, limit: pageSize });
            assert.equal(result.value.data.length, pageSize);
            assert.equal(result.value.data[0].index, offset);
            check(phase, result);
          };
          await page('first', 0);
          const timeline = await invoke('preview_session_user_prompts_guarded', { ...args, expectedRevision });
          assert(timeline.value.data.total_events >= messages && timeline.value.data.prompts.length > 0);
          check('timeline', timeline);
          for (const offset of offsets) await page(`next-${offset}`, offset);
          await page('deep', deepOffset);
          const reopen = await invoke('preview_session_range_guarded', { ...args, offset: 0, limit: pageSize });
          assert.equal(reopen.value.data.length, pageSize);
          check('reopen', reopen);
        });
      }
    }
  }
  const summary = stores.flatMap(({ store, bytes }) => targets.map(({ label }) => {
    const data = samples.filter(sample => sample.store === store && sample.label === label);
    const timings = phase => latencyStatistics(data.filter(sample => sample.phase === phase).map(sample => sample.ms));
    return {
      store, label, db_bytes: bytes, first: timings('first'), reopen: timings('reopen'), timeline: timings('timeline'), deep: timings('deep'),
      next_page: latencyStatistics(data.filter(sample => sample.phase.startsWith('next-')).map(sample => sample.ms)),
      ten_pages: latencyStatistics(Array.from({ length: rounds }, (_, round) => data
        .filter(sample => sample.round === round + 1 && sample.phase.startsWith('next-')).reduce((sum, sample) => sum + sample.ms, 0))),
    };
  }));
  const result = {
    versions, rounds, messages, text_bytes: textBytes, page_size: pageSize, offsets, deep_offset: deepOffset,
    node: process.version, platform: process.platform, arch: process.arch,
    scope: 'HTTP complete body latency. Fresh WebUI process for each run, warm OS file cache, stable same fixtures and alternating binary order. Checks page/timeline digests outside timing. Excludes frontend rendering.',
    summary, samples,
  };
  await writeFile(options.output, JSON.stringify(result, null, 2) + '\n', { flag: 'wx' });
  console.log(JSON.stringify(summary, null, 2));
} finally {
  assert.equal(await realpath(root), root, 'Synthetic directory was replaced');
  assert.equal(dirname(root), temp);
  await rm(root, { recursive: true, force: true });
}
