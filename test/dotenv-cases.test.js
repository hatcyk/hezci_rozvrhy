const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');

const { build, FIXTURE } = require('../tools/dotenv-cases');

// The Rust server reads the same .env with its own port of dotenv's parser and is tested
// against this fixture (server-rs/tests/dotenv_cases.rs). When this test fails after an
// upgrade of dotenv, the package reads some file differently than before: run
// `node tools/dotenv-cases.js`, then make server-rs/src/dotenv.rs follow.
test('server-rs/tests/fixtures/dotenv-cases.json is what the installed dotenv reads', () => {
    const fixture = JSON.parse(fs.readFileSync(FIXTURE, 'utf8'));
    const now = JSON.parse(JSON.stringify(build()));
    assert.equal(fixture.length, now.length);
    for (let i = 0; i < now.length; i++) assert.deepEqual(fixture[i], now[i], `case ${i}: ${JSON.stringify(now[i].src)}`);
    assert.ok(fixture.length > 2000);
});

test('the fixture covers the lines of a real .env: a quoted password that starts with #', () => {
    const fixture = JSON.parse(fs.readFileSync(FIXTURE, 'utf8'));
    const password = fixture.find((c) => c.src.includes("BAKALARI_PASSWORD='#"));
    assert.equal(password.parsed.BAKALARI_PASSWORD, '#Tajne heslo$1\\n');
    assert.equal(password.parsed.RUN_SCHEDULER, '1');
    assert.ok(fixture.every((c) => !/[\u2028\u2029]/.test(c.src)), 'U+2028/U+2029 are refused by the Rust reader, not compared');
});
