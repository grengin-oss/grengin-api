// End-to-end check of Grengin's own web search: a model without built-in search calls the
// web_search tool, the backend queries SearXNG, emits web_search events and feeds the results
// back to the model, which then answers. Runs against a disposable database:
//   DATABASE_URL=... APP_KEY=... JWT_SECRET=... GRENGIN_BACKEND_ROOT=<repo>
//   GRENGIN_BACKEND_BINARY=<repo>/target/debug/grengin-api node tests/web-search/http.mjs
import assert from 'node:assert/strict';
import { createHmac, randomUUID } from 'node:crypto';
import { execFileSync, spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { mkdtempSync, openSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const root = process.env.GRENGIN_BACKEND_ROOT ?? new URL('../..', import.meta.url).pathname;
const manifest = JSON.parse(readFileSync(join(root, 'llm-plugin/examples/openai-compatible.provider.json'), 'utf8'));
const sql = q => execFileSync('psql', ['-XAt', '-v', 'ON_ERROR_STOP=1', process.env.DATABASE_URL, '-c', q], { encoding: 'utf8' }).trim();
const admin = randomUUID();
let checks = 0;
const ok = (name, cond, detail = '') => { assert.ok(cond, `${name} ${detail}`); console.log(`PASS ${++checks}: ${name}`); };
const bearer = id => {
  const parts = [{ alg: 'HS256', typ: 'JWT' }, { user_id: id, sub: `${id}@example.invalid`, name: 'Web search test', token_use: 'access', exp: Math.floor(Date.now() / 1000) + 1800 }]
    .map(v => Buffer.from(JSON.stringify(v)).toString('base64url')).join('.');
  return `${parts}.${createHmac('sha256', process.env.JWT_SECRET).update(parts).digest('base64url')}`;
};

// Mock SearXNG.
const searxQueries = [];
const searx = createServer((req, res) => {
  const url = new URL(req.url, 'http://x');
  if (url.pathname === '/search' && url.searchParams.get('format') === 'json') {
    searxQueries.push(url.searchParams.get('q'));
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify({ results: [
      { url: 'https://example.com/grengin-0915', title: 'Grengin 0.9.15 released', content: 'Release notes for Grengin 0.9.15.', engine: 'mock', publishedDate: '2026-12-02T00:00:00' },
      { url: 'javascript:alert(1)', title: 'dropped' },
    ] }));
  }
  res.writeHead(404); res.end();
});
searx.listen(0, '127.0.0.1'); await once(searx, 'listening');

// Mock model with no built-in search: asks for web_search, then answers from the result.
const modelRequests = [];
const model = createServer((req, res) => {
  let body = ''; req.on('data', c => { body += c; });
  req.on('end', () => {
    if (req.method === 'GET' && req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      return res.end(JSON.stringify({ object: 'list', data: [{ id: 'mock-chat', object: 'model' }] }));
    }
    const parsed = JSON.parse(body || '{}');
    modelRequests.push(parsed);
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    const chunk = d => res.write(`data: ${JSON.stringify(d)}\n\n`);
    const toolMessage = (parsed.messages ?? []).find(m => m.role === 'tool');
    if (!toolMessage) {
      chunk({ choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'call_ws_1', type: 'function', function: { name: 'web_search', arguments: '' } }] }, finish_reason: null }] });
      chunk({ choices: [{ index: 0, delta: { tool_calls: [{ index: 0, function: { arguments: '{"query":"grengin 0.9.15 release"}' } }] }, finish_reason: null }] });
      chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } });
    } else {
      chunk({ choices: [{ index: 0, delta: { role: 'assistant', content: 'Grengin 0.9.15 is out (https://example.com/grengin-0915).' }, finish_reason: null }] });
      chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 20, completion_tokens: 9, total_tokens: 29 } });
    }
    res.write('data: [DONE]\n\n'); res.end();
  });
});
model.listen(0, '127.0.0.1'); await once(model, 'listening');

const scratch = mkdtempSync(join(tmpdir(), 'web-search-'));
const port = 20000 + Math.floor(Math.random() * 20000);
const api = `http://127.0.0.1:${port}`;
const log = openSync(join(scratch, 'backend.log'), 'a');
const backend = spawn(process.env.GRENGIN_BACKEND_BINARY, [], {
  cwd: process.env.GRENGIN_BACKEND_ROOT,
  env: { PATH: process.env.PATH, HOME: process.env.HOME, DATABASE_URL: process.env.DATABASE_URL, APP_KEY: process.env.APP_KEY, JWT_SECRET: process.env.JWT_SECRET, HOST: '127.0.0.1', PORT: String(port), REDIRECT_URL: 'http://localhost:5173', RAG_ENABLED: 'false', FILE_STORAGE_ROOT: `${scratch}/files`, WEB_SEARCH_SEARXNG_URL: `http://127.0.0.1:${searx.address().port}/` },
  stdio: ['ignore', log, log],
});
try {
  for (let i = 0; ; i++) {
    if (backend.exitCode !== null) throw new Error('backend exited; see ' + join(scratch, 'backend.log'));
    try { if ((await fetch(api + '/', { signal: AbortSignal.timeout(1000) })).ok) break; } catch {}
    if (i > 240) throw new Error('backend readiness timed out');
    await new Promise(r => setTimeout(r, 250));
  }
  sql(`INSERT INTO users(id,status,email,"emailVerified",name,"mfaEnabled","createdAt","updatedAt","lastLoginAt","isIndependent") VALUES ('${admin}','active','${admin}@example.invalid',true,'Web search test',false,now(),now(),now(),true)`);
  sql(`INSERT INTO user_role_assignments(id,"userId","roleId","assignedBy","createdAt","updatedAt") SELECT gen_random_uuid(),'${admin}',id,'${admin}',now(),now() FROM roles WHERE name='Super Admin'`);
  const call = async (method, path, body, status) => {
    const r = await fetch(api + path, { method, headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${bearer(admin)}` }, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(60000) });
    const text = await r.text();
    if (status !== undefined) assert.equal(r.status, status, `${method} ${path} -> ${r.status}: ${text.slice(0, 600)}`);
    return text;
  };
  const config = { manifest: { ...manifest, id: 'searchless', name: 'Searchless' }, configuration: {}, baseUrlOverride: `http://127.0.0.1:${model.address().port}/v1/`, allowInsecureHttp: true, allowPrivateNetwork: true };
  await call('POST', '/admin/ai-engines', { display_name: 'Searchless', api_key: 'sk-local', is_enabled: true, whitelisted_models: ['mock-chat'], default_model: 'mock-chat', plugin_config: config }, 201);

  const picker = JSON.parse(await call('GET', '/models', undefined, 200));
  const offeredModel = picker.providers.find(p => p.key === 'searchless')?.models.find(m => m.key === 'mock-chat');
  ok('0 the picker offers web search for a tool-capable model without built-in search', offeredModel?.supports_web_search === true, JSON.stringify(offeredModel ?? null).slice(0, 300));

  const stream = await call('POST', '/chat/stream', { provider: 'searchless', model_name: 'mock-chat', web_search: true, messages: [{ role: 'user', content: 'What is new in Grengin?', files: [] }] }, 200);
  const events = [...stream.matchAll(/^data: (.+)$/gm)].flatMap(m => { try { return [JSON.parse(m[1])]; } catch { return []; } });
  const toolCall = events.map(e => e.tool_call).find(Boolean);
  const toolResult = events.map(e => e.tool_result).find(Boolean);

  const offered = r => (r.tools ?? []).some(t => (t.function?.name ?? t.name) === 'web_search');
  ok('1 the model was offered the web_search tool', modelRequests.some(offered));
  ok('2 a web_search tool_call event carries the query', toolCall?.kind === 'web_search' && toolCall?.web_search?.query === 'grengin 0.9.15 release', JSON.stringify(toolCall));
  ok('3 SearXNG received the query', searxQueries.includes('grengin 0.9.15 release'), JSON.stringify(searxQueries));
  ok('4 the tool_result event lists the web results only', toolResult?.kind === 'web_search' && toolResult?.status === 'success' && JSON.stringify(toolResult?.web_search?.results?.map(r => r.url)) === JSON.stringify(['https://example.com/grengin-0915']), JSON.stringify(toolResult));
  const toolMessage = modelRequests.flatMap(r => r.messages ?? []).find(m => m.role === 'tool');
  ok('5 the results went back to the model', !!toolMessage && JSON.stringify(toolMessage).includes('https://example.com/grengin-0915'), JSON.stringify(toolMessage ?? null).slice(0, 400));
  ok('6 the reply streams the answer', stream.includes('Grengin 0.9.15 is out') && !stream.includes('ai_error'), stream.slice(-400));

  const before = modelRequests.length;
  const plain = await call('POST', '/chat/stream', { provider: 'searchless', model_name: 'mock-chat', web_search: false, messages: [{ role: 'user', content: 'Hi', files: [] }] }, 200);
  ok('7 without web search the tool is not offered', !modelRequests.slice(before).some(offered) && plain.length > 0);

  console.log(`Web search checks passed: ${checks}.`);
} finally {
  if (backend.exitCode === null) { backend.kill('SIGTERM'); await once(backend, 'exit'); }
  searx.close(); model.close();
}
