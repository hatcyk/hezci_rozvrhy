// GitHub Actions configuration (.github/), read as text: pinned actions,
// least-privilege tokens, the prefetch job that holds the production secrets,
// and the emulator job for firestore.rules. Nothing is executed.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.join(__dirname, '..');
const WF_DIR = path.join(ROOT, '.github', 'workflows');
const workflows = Object.fromEntries(fs.readdirSync(WF_DIR)
    .filter(f => f.endsWith('.yml'))
    .map(f => [f, fs.readFileSync(path.join(WF_DIR, f), 'utf8')]));

/** Text of the step `- name: <name>` up to the next step. */
function step(src, name) {
    const start = src.indexOf(`- name: ${name}`);
    assert.ok(start >= 0, `step "${name}" not found`);
    const next = src.indexOf('\n      - ', start + 1);
    return src.slice(start, next < 0 ? undefined : next);
}

test('workflows: každá akce je připnutá na celé SHA s komentářem verze', () => {
    let count = 0;
    for (const [file, src] of Object.entries(workflows)) {
        for (const m of src.matchAll(/^\s*-?\s*uses:\s*(.+)$/gm)) {
            count++;
            assert.match(m[1], /^[\w.-]+\/[\w.-]+@[0-9a-f]{40} # v\d+\.\d+\.\d+$/, `${file}: ${m[1]}`);
        }
    }
    assert.ok(count >= 8, `jen ${count} použití akcí - čte test správné soubory?`);
});

test('workflows: každý má blok permissions, volání cronu bez repa dostanou {}', () => {
    for (const [file, src] of Object.entries(workflows)) {
        assert.match(src, /^permissions:/m, `${file}: chybí permissions (jinak platí výchozí práva tokenu repozitáře)`);
    }
    for (const file of ['cleanup.yml', 'lesson-reminders.yml', 'process-notifications.yml']) {
        assert.match(workflows[file], /^permissions: \{\}$/m, file);
        assert.doesNotMatch(workflows[file], /actions\/checkout/, `${file}: s checkoutem potřebuje contents: read`);
    }
});

test('dependabot hlídá verze akcí', () => {
    const src = fs.readFileSync(path.join(ROOT, '.github', 'dependabot.yml'), 'utf8');
    assert.match(src, /^version: 2$/m);
    assert.match(src, /package-ecosystem: ['"]?github-actions['"]?\s+directory: ['"]?\/['"]?\s+schedule:\s+interval: ['"]?monthly/);
});

test('prefetch.yml: instalace bez skriptů balíčků a viditelné selhání volání cronu', () => {
    const src = workflows['prefetch.yml'];
    // install scripts would run in the job that later gets BAKALARI_PASSWORD and the service account
    assert.match(step(src, 'Install dependencies'), /run: npm ci --omit=dev --ignore-scripts$/m);
    const notify = step(src, 'Process notifications after prefetch');
    // 401 (CRON_SECRET differs from Vercel) and 503 (not set) must fail the step
    assert.match(notify, /--fail(-with-body)?\b/);
    assert.match(notify, /--retry \d/);
    assert.doesNotMatch(notify, /\|\|/, 'chyba se nesmí spolknout (|| echo, || true)');
    assert.match(notify, /\/api\/cron\/process-notifications/);
});

test('rules.yml: emulátor pravidel při změně pravidel nebo jejich testu', () => {
    const src = workflows['rules.yml'];
    assert.ok(src, 'chybí .github/workflows/rules.yml');
    assert.match(src, /^ {2}push:\n {4}branches: \[dev, main\]\n {4}paths:/m);
    assert.match(src, /^ {2}pull_request:\n {4}paths:/m);
    for (const p of ['firestore.rules', "'test/rules/**'", '.github/workflows/rules.yml']) {
        assert.equal(src.split(`      - ${p}\n`).length - 1, 2, `${p}: v paths u push i pull_request`);
    }
    assert.match(src, /^permissions:\n {2}contents: read$/m);
    assert.match(src, /distribution: temurin\s+java-version: '21'/);
    assert.match(src, /npm i --no-save --no-package-lock[^\n]*\n\s*@firebase\/rules-unit-testing@6\.0\.0 firebase@13\.1\.0 firebase-tools@15\.34\.2/);
    assert.match(src, /run: npm run test:rules$/m);

    const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, 'package.json'), 'utf8'));
    const script = pkg.scripts['test:rules'];
    assert.match(script, /^firebase emulators:exec --only firestore --project demo-lepsi-rozvrh /, 'jen projekt demo-* (nikdy skutečný Firebase)');
    assert.match(script, /node --test test\/rules\/firestore-rules\.emulator\.test\.mjs/);
    // the emulator test needs Java and packages that are not dependencies: keep it out of npm test
    assert.doesNotMatch('test/rules/firestore-rules.emulator.test.mjs', /\.test\.js$/);
    for (const dep of ['@firebase/rules-unit-testing', 'firebase', 'firebase-tools']) {
        assert.ok(!(dep in (pkg.dependencies || {})) && !(dep in (pkg.devDependencies || {})), `${dep} nepatří do package.json`);
    }
});

// keepalive.yml re-enables the scheduled workflows every week. On the own
// server (DEPLOYMENT.md, chapter 4) the jobs run from its cron and the GitHub
// copies are disabled by hand; re-enabling those would run every job twice
// (two prefetches, every notification sent twice). A fake `gh` stands in for
// the GitHub CLI, nothing leaves this machine.
test('keepalive.yml: ručně vypnutý workflow znovu nezapne, ostatní ano', (t) => {
    const { spawnSync } = require('node:child_process');
    const os = require('node:os');
    if (spawnSync('bash', ['--version']).status !== 0) return t.skip('bash není k dispozici');
    const src = workflows['keepalive.yml'];
    const lines = step(src, 'Re-enable scheduled workflows').split('\n');
    const at = lines.findIndex((l) => /^\s+run: \|\s*$/.test(l));
    assert.ok(at > 0, 'run: |');
    const body = lines.slice(at + 1).filter((l) => l.trim());
    const indent = Math.min(...body.map((l) => l.search(/\S/)));
    const script = body.map((l) => l.slice(indent)).join('\n');
    assert.doesNotMatch(script, /\$\{\{/, 'values come from env, not ${{ }}');

    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'keepalive-'));
    try {
        const log = path.join(dir, 'gh.log');
        fs.writeFileSync(path.join(dir, 'gh'), [
            '#!/usr/bin/env bash',
            'echo "$*" >> "$GH_LOG"',
            'if [ "$1" = api ]; then',
            '  wf=${2##*/}; v="STATE_${wf//[.-]/_}"',
            '  [ "${!v}" = fail ] && exit 1',
            '  echo "${!v:-active}"',
            'fi',
        ].join('\n'), { mode: 0o755 });
        const r = spawnSync('bash', ['-e', '-c', script], {
            encoding: 'utf8',
            env: {
                PATH: `${dir}:${process.env.PATH}`, GH_LOG: log, REPO: 'owner/repo', GH_TOKEN: 'x',
                STATE_prefetch_yml: 'disabled_manually', STATE_cleanup_yml: 'disabled_inactivity', STATE_lesson_reminders_yml: 'fail',
            },
        });
        assert.equal(r.status, 0, r.stdout + r.stderr);
        const enabled = fs.readFileSync(log, 'utf8').split('\n').filter((l) => l.startsWith('workflow enable'))
            .map((l) => l.split(' ')[2]);
        assert.deepEqual(enabled.sort(), ['check-status.yml', 'cleanup.yml', 'keepalive.yml', 'process-notifications.yml']);
        assert.match(r.stdout, /prefetch\.yml.*disabled_manually/);
        assert.match(fs.readFileSync(log, 'utf8'), /^workflow enable cleanup\.yml --repo owner\/repo$/m);
    } finally {
        fs.rmSync(dir, { recursive: true, force: true });
    }
});
