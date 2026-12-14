// Prints the queue each chrome-devtools-mcp tool runs on, as the daemon reads it from
// nix/mcp-tool-queues.json: `page` (concurrency 'page': a queue per page when the call names a
// pageId) and `none` (concurrency 'none': outside every queue). Every other tool runs on the
// context queue. Usage: node nix/mcp-tool-queues.mjs <chrome-devtools-mcp package root>
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const root = process.argv[2];
if (!root) {
  throw new Error('usage: node nix/mcp-tool-queues.mjs <chrome-devtools-mcp package root>');
}
const srcDir = ['out/Default/gen/src', 'build/src']
  .map(dir => join(root, dir))
  .find(dir => existsSync(join(dir, 'tools/tools.js')));
if (!srcDir) {
  throw new Error(`no tools/tools.js under ${root}`);
}
const { createTools } = await import(pathToFileURL(join(srcDir, 'tools/tools.js')).href);
// Every category and experimental flag on, so every tool the server can offer is listed.
const tools = createTools(
  new Proxy({}, { get: (_, key) => key !== 'slim' && key !== 'then' }),
);
// Tools the Nix package adds for the daemon are known to the daemon already.
const added = new Set(['page_id_for_target']);
const queue = kind =>
  tools
    .filter(tool => !added.has(tool.name) && tool.concurrency === kind)
    .map(tool => tool.name)
    .sort();
const { version } = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
process.stdout.write(
  JSON.stringify({ version, page: queue('page'), none: queue('none') }, null, 2) + '\n',
);
