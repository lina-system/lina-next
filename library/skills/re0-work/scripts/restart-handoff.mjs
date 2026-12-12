import { copyFileSync, existsSync, globSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { spawnSync } from 'node:child_process';
import { parseArgs } from 'node:util';

const usage = 'Usage: node restart-handoff.mjs --repo <path> (--prepared <directory> | --prepared-branch <ref>) [--remote origin] [--ledger <glob or path>] [--snapshot-only] [--snapshot <directory>] [--restart-branch restart-v0] [--archive-message <message>] [--restart-message <message>]\nExit codes: 0 handoff printed (or --help), 2 precondition failed, 1 usage. Preconditions go to stderr; executable handoff goes to stdout.';
const quote = v => `'${v.replaceAll("'", "'\\''")}'`, portable = v => v.split(sep).join('/');
const inside = (parent, child) => { const p = relative(parent, child); return p === '' || (!isAbsolute(p) && p !== '..' && !p.startsWith(`..${sep}`)); };
const realTarget = target => { let anc = target; while (!existsSync(anc)) anc = dirname(anc); return resolve(realpathSync(anc), relative(anc, target)); };

let options;
try {
  options = parseArgs({ options: { repo: { type: 'string' }, prepared: { type: 'string' }, 'prepared-branch': { type: 'string' }, remote: { type: 'string', default: 'origin' }, ledger: { type: 'string', multiple: true, default: [] }, 'snapshot-only': { type: 'boolean', default: false }, snapshot: { type: 'string' }, 'restart-branch': { type: 'string' }, 'archive-message': { type: 'string' }, 'restart-message': { type: 'string' }, help: { type: 'boolean' } } }).values;
  if (options.help) { console.log(usage); process.exit(0); }
  if (!options.repo || !options.prepared === !options['prepared-branch'] || Object.values(options).some(v => v === '')) throw new Error('--repo and exactly one of --prepared or --prepared-branch are required; option values must not be empty.');
  if (options['prepared-branch'] && (options['restart-branch'] || options['restart-message'])) throw new Error('--restart-branch and --restart-message apply only to --prepared; a prepared branch already holds its commits.');
  if (options['snapshot-only'] && options['archive-message']) throw new Error('--archive-message does not apply with --snapshot-only, which makes no archive commit.');
} catch (error) { console.error(`${error.message}\n${usage}`); process.exit(1); }

try {
  const repo = realpathSync(resolve(options.repo)), run = (...args) => spawnSync('git', ['-C', repo, ...args], { encoding: 'utf8', env: { ...process.env, GIT_OPTIONAL_LOCKS: '0' } });
  const git = (...args) => { const r = run(...args); if (r.error || r.status !== 0) throw new Error(`git ${args[0]} failed: ${r.error?.message ?? r.stderr.trim()}`); return r.stdout.trim(); };
  let failed = false; const check = (cond, msg) => { console.error(`${cond ? 'PASS' : 'FAIL'}: ${msg}`); if (!cond) failed = true; };
  if (realpathSync(git('rev-parse', '--show-toplevel')) !== repo) throw new Error('--repo must name the checkout root');
  const remote = options.remote; if (remote.startsWith('-')) throw new Error('Invalid remote name');
  const url = git('remote', 'get-url', remote); check(url === git('remote', 'get-url', '--push', remote), 'remote fetch and push destinations agree');
  const oldTip = git('rev-parse', '--verify', 'refs/heads/main'), archive = `archive/${git('log', '-1', '--date=format:%Y%m%d-%H%M%S', '--format=%cd', oldTip)}`;
  const snapshotOnly = options['snapshot-only'], branchMode = Boolean(options['prepared-branch']), restart = options['restart-branch'] ?? 'restart-v0';
  const remoteRefs = new Map(git('ls-remote', '--heads', remote).split('\n').filter(Boolean).map(l => { const [tip, ref] = l.split(/\s+/); return [ref, tip]; }));
  check(git('status', '--porcelain') === '', 'working tree has no pending changes (git status --porcelain empty)');
  check(git('for-each-ref', '--format=%(refname)', `refs/heads/${archive}`) === '' && !remoteRefs.has(`refs/heads/${archive}`), `archive branch name unused locally and remotely: ${archive}`);
  const remoteMain = remoteRefs.get('refs/heads/main');
  check(remoteMain === oldTip, `remote main tip matches recorded old tip ${oldTip}; remote main=${remoteMain ?? 'missing'}${remoteMain === oldTip ? '' : ' (mismatch)'}`);

  const hook = resolve(repo, git('rev-parse', '--git-path', 'hooks/commit-msg')), hasHook = existsSync(hook) && statSync(hook).isFile();
  const checkMessage = (label, message) => {
    if (!hasHook) return; const scratch = mkdtempSync(join(tmpdir(), 're0-work-message-'));
    try { const file = join(scratch, 'COMMIT_EDITMSG'); writeFileSync(file, `${message}\n`); const res = run('hook', 'run', 'commit-msg', '--', file), said = `${res.stdout ?? ''} ${res.stderr ?? ''}`.replace(/\s+/g, ' ').trim(); check(res.status === 0, `${label} passes the repository's commit-msg hook${res.status === 0 ? '' : `: ${said || res.error?.message || `exit ${res.status}`}`}`); }
    finally { rmSync(scratch, { recursive: true, force: true }); }
  };
  if (!hasHook) console.error(`INFO: no commit-msg hook resolves at ${portable(hook)}; commit messages meet no repository check`);
  const archiveMessage = options['archive-message'] ?? 'chore(archive): keep the ledgers of the replaced line', restartMessage = options['restart-message'] ?? 'feat(v0.1.0): restart from proven contracts';
  if (!snapshotOnly) checkMessage('archive message', archiveMessage);

  let prepared, preparedTip;
  if (branchMode) {
    const ref = options['prepared-branch']; if (ref.startsWith('-')) throw new Error('Invalid prepared branch');
    preparedTip = git('rev-parse', '--verify', `${ref}^{commit}`);
    check(preparedTip !== oldTip, `prepared branch ${ref} differs from main (${preparedTip})`);
    check(run('merge-base', oldTip, preparedTip).status === 1, `prepared branch ${ref} is an orphan line sharing no history with main`);
    for (const c of git('rev-list', preparedTip).split('\n').filter(Boolean)) checkMessage(`prepared commit ${c.slice(0, 12)} message`, git('log', '-1', '--format=%B', c));
  } else {
    git('check-ref-format', `refs/heads/${restart}`); check(git('for-each-ref', '--format=%(refname)', `refs/heads/${restart}`) === '' && !remoteRefs.has(`refs/heads/${restart}`), `restart branch name unused locally and remotely: ${restart}`);
    checkMessage('restart message', restartMessage); prepared = resolve(options.prepared); const isDir = existsSync(prepared) && statSync(prepared).isDirectory();
    check(isDir, `prepared directory exists: ${portable(prepared)}`);
    if (isDir) { check(globSync('**/.git', { cwd: prepared }).length === 0, 'prepared directory contains no .git'); check(!inside(repo, realpathSync(prepared)) && !inside(realpathSync(prepared), repo), 'prepared tree is separate from the checkout'); }
  }
  // `cp -R` and `git switch` write the prepared tree over the checkout, and an ignored file there has no copy anywhere
  // else: a prepared path equal to an ignored file, or one that is its folder or lies under it, refuses the handoff.
  const preparedFiles = branchMode ? git('ls-tree', '-r', '-z', '--name-only', preparedTip).split('\0').filter(Boolean)
    : prepared && existsSync(prepared) && statSync(prepared).isDirectory() ? readdirSync(prepared, { recursive: true, withFileTypes: true }).filter(e => !e.isDirectory()).map(e => relative(prepared, join(e.parentPath, e.name)).split(sep).join('/')) : [];
  const ancestors = p => p.split('/').slice(0, -1).map((_, i, parts) => parts.slice(0, i + 1).join('/'));
  const claimed = new Set(preparedFiles.flatMap(p => [p, ...ancestors(p)]));
  const overwritten = git('ls-files', '-z', '--others', '--ignored', '--exclude-standard').split('\0').filter(Boolean).filter(p => claimed.has(p) || ancestors(p).some(a => preparedFiles.includes(a)));
  check(overwritten.length === 0, `prepared tree overwrites no ignored file of the checkout${overwritten.length ? `: ${overwritten.join(', ')}` : ''}`);
  if (failed) process.exit(2);

  const ledgers = new Set();
  for (const pattern of ['.omo/evidence/*/ROUNDS.md', '.omo/ulw-execute/ledger.jsonl', '.omo/ulw-loop/*/ledger.jsonl', ...options.ledger]) {
    const literal = resolve(repo, pattern), matches = existsSync(literal) ? [literal] : globSync(portable(pattern), { cwd: repo }).map(p => resolve(repo, p));
    if (options.ledger.includes(pattern) && matches.length === 0) throw new Error(`Ledger path matched no files: ${pattern}`);
    for (const p of matches) {
      const name = portable(relative(repo, p));
      if (!inside(repo, p) || !inside(repo, realpathSync(p)) || !lstatSync(p).isFile()) throw new Error(`Ledger must be a regular file inside the checkout: ${name}`);
      if (name.startsWith('docs/')) throw new Error(`Ledger cannot be carried under docs/: ${name}`);
      git('check-ignore', '--quiet', '--', name); ledgers.add(name);
    }
  }
  const files = [...ledgers].sort();
  if (branchMode && files.length) { const tracked = git('ls-tree', '-r', '--name-only', preparedTip, '--', ...files); check(tracked === '', `prepared branch tracks no ledger${tracked ? `: ${tracked.split('\n').join(', ')}` : ''}`); if (failed) process.exit(2); }
  const snapshot = resolve(options.snapshot ?? resolve(dirname(repo), `${basename(repo)}-restart-snapshot`)), actualSnapshot = realTarget(snapshot);
  if (inside(repo, actualSnapshot) || inside(actualSnapshot, repo) || (prepared && (inside(prepared, actualSnapshot) || inside(actualSnapshot, prepared)))) throw new Error('Snapshot directory must be separate from the checkout and prepared tree');
  for (const file of files) { const dest = resolve(snapshot, file); if (!inside(actualSnapshot, realTarget(dest))) throw new Error(`Snapshot path escapes its directory: ${file}`); if (existsSync(dest) && !lstatSync(dest).isFile()) throw new Error(`Snapshot target is not a regular file: ${file}`); }
  for (const file of files) { const dest = resolve(snapshot, file); mkdirSync(dirname(dest), { recursive: true }); copyFileSync(resolve(repo, file), dest); }
  console.error(`PASS: snapshotted ${files.length} ignored ledger file(s) to ${portable(snapshot)}${snapshotOnly ? '; the snapshot is their only address' : ''}`);

  let readback = `${snapshot}-readback`; for (let suffix = 1; existsSync(readback); suffix++) readback = `${snapshot}-readback-${suffix}`;
  const cloneSource = existsSync(resolve(repo, url)) ? portable(realpathSync(resolve(repo, url))) : url, pathQuote = p => quote(portable(p)), inRepo = f => pathQuote(resolve(repo, f));
  const restore = () => files.flatMap(f => [`mkdir -p ${pathQuote(dirname(resolve(repo, f)))}`, `cp ${pathQuote(resolve(snapshot, f))} ${inRepo(f)}`]);
  const lines = ['set -eu', `cd ${pathQuote(repo)}`], human = (action, note = '') => lines.push({ action, note });
  if (snapshotOnly) lines.push(`git branch ${quote(archive)} ${quote(oldTip)}`);
  else { lines.push(`git switch -c ${quote(archive)} ${quote(oldTip)}`, ...restore()); if (files.length) lines.push(`git add -f -- ${files.map(inRepo).join(' ')}`); lines.push('git diff --cached --stat', `git commit -m ${quote(archiveMessage)}${files.length ? '' : ' --allow-empty'}`); }
  human('push'); lines.push(`git push ${quote(remote)} ${quote(`refs/heads/${archive}:refs/heads/${archive}`)}`);
  if (branchMode) lines.push('git switch --detach --quiet', `git update-ref -m ${quote(`restart: main to ${options['prepared-branch']}`)} refs/heads/main ${preparedTip} ${oldTip}`, 'git switch --no-overwrite-ignore main');
  else { lines.push(`git switch --orphan ${quote(restart)}`, `cp -R ${pathQuote(`${prepared}/.`)} .`, 'git add --all'); if (files.length) lines.push(`test -z "$(git ls-files -- ${files.map(inRepo).join(' ')})"`); lines.push(`git commit -m ${quote(restartMessage)}`, 'git branch -M main'); }
  if (!snapshotOnly) lines.push(...restore());
  human('forced push', ' In a conversation or goal session the core asks at this command, and that ask is the go.'); lines.push(`git push --force-with-lease=refs/heads/main:${oldTip} ${quote(remote)} main`, `git clone --branch main -- ${quote(cloneSource)} ${pathQuote(readback)}`, `cd ${pathQuote(readback)}`, `git checkout ${quote(archive)}`);
  if (snapshotOnly) lines.push(`test "$(git rev-parse HEAD)" = ${oldTip}`, ...files.map(f => `test -f ${pathQuote(resolve(snapshot, f))}`)); else lines.push(...files.map(f => `cat ${pathQuote(resolve(readback, f))}`));
  lines.push(...(branchMode ? ['git rev-parse main', `test "$(git rev-parse main)" = ${preparedTip}`] : ['git rev-list --count main', 'test "$(git rev-list --count main)" = 1']));
  console.log(lines.map(l => typeof l === 'string' ? l : `# STOP: the person's go comes before this ${l.action}.${l.note}`).join('\n'));
} catch (error) { console.error(`FAIL: ${error.message.replace(/[\r\n]+/g, ' ')}`); process.exitCode = 2; }
