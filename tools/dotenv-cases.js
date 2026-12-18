#!/usr/bin/env node
/**
 * Writes server-rs/tests/fixtures/dotenv-cases.json: `.env` texts and what the real
 * dotenv package reads from each. The Rust server reads the same file with its own port
 * of that parser (server-rs/src/dotenv.rs); server-rs/tests/dotenv_cases.rs compares the
 * port with this file and test/dotenv-cases.test.js compares this file with the package,
 * so an upgrade of dotenv that reads a file differently fails a test.
 *
 *   node tools/dotenv-cases.js            # rewrite the fixture
 *   node tools/dotenv-cases.js --print    # print it instead (the test uses build())
 */
const fs = require('fs');
const path = require('path');
const dotenv = require('dotenv');

const FIXTURE = path.join(__dirname, '..', 'server-rs', 'tests', 'fixtures', 'dotenv-cases.json');

// Texts somebody could really save as .env, and the corners of the parser.
const WRITTEN = [
    'PORT=3002\nNODE_ENV=production\n',
    "BAKALARI_USERNAME=novak12345\nBAKALARI_PASSWORD='#Tajne heslo$1\\n'\nRUN_SCHEDULER=1\n",
    'BAKALARI_PASSWORD="#Tajne heslo$1\\n"\n',
    'BAKALARI_PASSWORD=#Tajne\nA=1\n',
    'BAKALARI_PASSWORD=Tajne#heslo\n',
    'BAKALARI_PASSWORD=Tajne heslo # poznamka\n',
    "ADMIN_SECRET='x/y+z=='\nADMIN_SECRET2=x/y+z==\n",
    "BAKALARI_USER_AGENT='LepsiRozvrh/2.0 (+https://example.cz; kontakt)'\n",
    'BAKALARI_USER_AGENT=LepsiRozvrh/2.0 (+https://example.cz; kontakt)\n',
    'FIREBASE_SERVICE_ACCOUNT={"type":"service_account","private_key":"-----BEGIN PRIVATE KEY-----\\nAAA\\n-----END PRIVATE KEY-----\\n"}\n',
    'FIREBASE_SERVICE_ACCOUNT=\'{"type":"service_account","private_key":"-----BEGIN PRIVATE KEY-----\\nAAA\\n"}\'\n',
    'FIREBASE_SERVICE_ACCOUNT="{\\"private_key\\":\\"a\\nb\\"}"\n',
    'A="first line\nsecond line"\nB=2\n',
    "A='first line\nsecond line'\nB=2\n",
    'A=`back "tick" \'s`\n',
    'A="unclosed\nB=2\n',
    "A='unclosed\nB=2\n",
    "A='a' x 'b'\n",
    'A="a" x "b" # c\n',
    'A=\n B = 2 \n\tC\t=\t3\t\n',
    'export A=1\nexport   B = 2\nexportC=3\n',
    'A: yaml\nB:no-space\nC:  two\n',
    'A=1\r\nB=2\r\n',
    'A=1\rB=2\r',
    '\uFEFFA=1\nB=2\n',
    'A=0\nB=2\nA=1\n',
    '__proto__=x\nconstructor=y\ntoString=z\nA=1\n',
    'A.b-c_9=1\n0=zero\n10=ten\n2=two\n',
    'É=1\nA B=1\n=nokey\nA=1\n',
    'A=$HOME ${HOME} $(id)\nB="$A"\nC=\'$A\'\n',
    'A=a\\nb\nB="a\\nb\\rc\\td"\nC=\'a\\nb\'\nD="a\\\\nb"\n',
    'A="say \\"hi\\""\nB=\'it\\\'s\'\nC=`a\\`b`\n',
    'A=  padded  \nB="  padded  "\nC=\u00a0nbsp\u00a0\n',
    'A="x"y\nB=\'x\'y\nC="x" "y"\n',
    '#A=1\n # B=2\nC=3 #D=4\n',
    'A=1 B=2\nC==3\nD===\n',
    '\n\n\nA=1\n\n\n',
    'A\nB=2\n',
    'A="multi\n\nline\n"\n',
    'A=\'\'\nB=""\nC=``\nD=\'\nE="\n',
    'A=1\0B\nC="x\0y"\n',
    'A= # only a comment\nB=#\nC= \'q\' # c\n',
];

// A small deterministic generator: the same cases on every machine.
function mulberry32(seed) {
    let a = seed >>> 0;
    return () => {
        a = (a + 0x6D2B79F5) >>> 0;
        let t = a;
        t = Math.imul(t ^ (t >>> 15), t | 1);
        t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
}

const PIECES = [
    'A', 'B', 'key', 'K_1', 'a.b', 'x-y', '=', '=', '=', ':', ' ', ' ', '\t', '\n', '\n', '\n', '\r', '\r\n',
    '#', "'", "'", '"', '"', '`', '\\', '\\n', '\\r', "\\'", '\\"', 'n', 'r', '$', '{', '}', 'export ', 'export',
    '\uFEFF', '\u00a0', '\u0085', '\u3000', 'é', 'ž', '0', '9', '/', '+', '(', ')', ';', '\0', '😀',
];

function generated(count) {
    const random = mulberry32(20261218);
    const cases = [];
    for (let i = 0; i < count; i++) {
        const length = 1 + Math.floor(random() * 14);
        let src = '';
        for (let j = 0; j < length; j++) src += PIECES[Math.floor(random() * PIECES.length)];
        cases.push(src);
    }
    return cases;
}

function build() {
    const sources = [...new Set([...WRITTEN, ...generated(2500)])];
    return sources.map((src) => ({ src, parsed: dotenv.parse(src) }));
}

if (require.main === module) {
    const text = `${JSON.stringify(build())}\n`;
    if (process.argv.includes('--print')) process.stdout.write(text);
    else {
        fs.writeFileSync(FIXTURE, text);
        console.log(`${path.relative(process.cwd(), FIXTURE)}: ${build().length} cases, dotenv ${require('dotenv/package.json').version}`);
    }
}

module.exports = { build, FIXTURE };
