import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

// ck --help lists its built-in commands under "commands:". `help` only prints
// another command's help, so it gets no reference page of its own.
function listedDomains(help: string): string[] {
  const lines = help.split('\n');
  const start = lines.indexOf('commands:');
  const domains = new Set<string>();
  for (const line of start < 0 ? [] : lines.slice(start + 1)) {
    const domain = /^[ \t]+(\S+)/.exec(line)?.[1];
    if (!domain) break;
    if (!/^[a-zA-Z0-9][a-zA-Z0-9_-]*$/.test(domain) || domains.has(domain)) {
      throw new Error(`ck --help: invalid or repeated command ${JSON.stringify(domain)}`);
    }
    if (domain !== 'help') domains.add(domain);
  }
  if (!domains.size) throw new Error('ck --help: no commands listed');
  return [...domains];
}

function page(domain: string, help: string): string {
  // Use a fence longer than any run of backticks in the help itself.
  let length = 3;
  for (const match of help.matchAll(/`+/g)) length = Math.max(length, match[0].length + 1);
  const fence = '`'.repeat(length);
  return `---\ntitle: "ck ${domain}"\n---\n\n${fence}\n${help}${help.endsWith('\n') ? '' : '\n'}${fence}\n`;
}

export function writeCommandReference(directory: string) {
  const bin = process.env.CK_BIN;
  if (!bin) throw new Error('Set CK_BIN to the path to the ck executable');
  const executable = resolve(bin);
  const isolated = mkdtempSync(join(tmpdir(), 'ck-reference-'));
  try {
    // ck discovers commands in the managed data home and on PATH. An empty
    // directory, rather than an empty PATH string, excludes the current directory too.
    const path = join(isolated, 'bin');
    const home = join(isolated, 'home');
    const data = join(isolated, 'data');
    for (const dir of [path, home, data]) mkdirSync(dir);
    const env = {
      NODE_ENV: process.env.NODE_ENV,
      PATH: path,
      HOME: home,
      XDG_DATA_HOME: data,
      USERPROFILE: home,
      LOCALAPPDATA: data,
    };

    function run(command: string, args: string[]): string {
      const { error, status, signal, stdout, stderr } = spawnSync(executable, args, { env, encoding: 'utf8' });
      if (error) throw new Error(`${command}: ${error.message}`);
      if (status !== 0) {
        const detail = stderr.trim();
        throw new Error(`${command}: ${signal ? `terminated by ${signal}` : `exited with status ${status}`}${detail ? `: ${detail}` : ''}`);
      }
      if (!stdout.trim()) throw new Error(`${command}: empty help output`);
      return stdout.replaceAll('\r\n', '\n');
    }

    const topHelp = run('ck --help', ['--help']);
    const domains = listedDomains(topHelp);
    mkdirSync(directory, { recursive: true });
    for (const domain of domains) {
      const help = run(`ck ${domain}`, ['help', domain]);
      if (help.trim() === topHelp.trim()) throw new Error(`ck ${domain}: returned top-level help`);
      writeFileSync(join(directory, `${domain}.md`), page(domain, help));
    }
    writeFileSync(join(directory, 'meta.json'), `${JSON.stringify({ title: 'Command reference', pages: domains }, null, 2)}\n`);
  } finally {
    rmSync(isolated, { recursive: true, force: true });
  }
}
