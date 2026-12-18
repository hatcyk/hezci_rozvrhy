#!/usr/bin/env node

/**
 * Export of every collection the server keeps in Firestore into one JSON Lines file,
 * read through the Admin SDK (the reader the Node server has used in production), for
 * `import_firestore --from-file` of the Rust server (server-rs/STORAGE.md, "Moving the data").
 *
 *   node scripts/export-firestore.js <file.jsonl>
 *
 * The file:
 *   line 1      {"format":"lepsi-rozvrh/firestore-export@1","exportedAt":"<ISO>","collections":[...]}
 *   per doc     {"path":"<collection>/<id>","data":{...}}
 *   last line   {"end":true,"documents":N,"counts":{"<collection>":n,...}}
 * A file without the last line is truncated: the import refuses it.
 *
 * Values:
 * - A Firestore Timestamp becomes {"$timestamp":"<ISO 8601, milliseconds, Z>"}, at any depth.
 *   Sub-millisecond precision is not kept: the time is `toDate()` (rounded to the nearest
 *   millisecond), which is all the Node server ever reads of a Timestamp. `--check` of the
 *   import compares timestamps at that precision.
 * - Numbers are what the SDK gives (a JS number; an integer beyond 2^53 already arrives
 *   rounded, the value the Node server uses). NaN and ±Infinity are written as null (as the
 *   Rust reader of Firestore reads them) and counted in the summary.
 * - GeoPoint, DocumentReference, bytes (Buffer), vector values, BigInt and anything else that
 *   is not plain JSON stop the export with an error naming the document path and the field
 *   (never the value): nothing is written lossily without notice. So does a map whose only key
 *   is `$timestamp` with a string value, which the import would read as a timestamp.
 *
 * Collections are read in pages ordered by document id, and every document is written as
 * soon as it is read, so memory stays bounded. Root collections that exist in Firestore but
 * are not in the list are named ("not exported: ...") so a forgotten one is noticed.
 *
 * The file holds push tokens: it is created with mode 0600, never overwrites an existing
 * file, is removed again when the export fails, and may not be inside the repository
 * (public/ is served to everyone, and git could pick it up). Delete it after the import.
 * Only names and counts are printed, never document content.
 *
 * Exit code: 0 done, 2 usage error or refusal (file exists, path inside the repository),
 * 1 the export failed (the partial file is removed).
 */

const fs = require('fs');
const path = require('path');
const { FieldPath, Timestamp } = require('firebase-admin/firestore');

const FORMAT = 'lepsi-rozvrh/firestore-export@1';
/**
 * The collections, with the same names in the same order as `COLLECTIONS` of
 * server-rs/src/store_copy.rs (a test checks it). One literal per collection, so that
 * test/firestore-rules.test.js sees every collection this script reads.
 */
const SOURCES = {
    users: (db) => db.collection('users'),
    userMigrations: (db) => db.collection('userMigrations'),
    system: (db) => db.collection('system'),
    metadata: (db) => db.collection('metadata'),
    definitions: (db) => db.collection('definitions'),
    timetables: (db) => db.collection('timetables'),
    aggregates: (db) => db.collection('aggregates'),
    changes: (db) => db.collection('changes'),
    runs: (db) => db.collection('runs'),
    audit: (db) => db.collection('audit'),
    lesson_notifications_sent: (db) => db.collection('lesson_notifications_sent'),
};
const COLLECTIONS = Object.keys(SOURCES);
const PAGE_SIZE = 300;
const TS_KEY = '$timestamp';
const REPOSITORY = path.resolve(__dirname, '..');

/** A refusal before anything was written: exit code 2. */
class Refusal extends Error {}

/** `a.b[2].c`: where a value sits in a document (names and indexes only). */
function fieldName(parent, key) {
    if (typeof key === 'number') return `${parent}[${key}]`;
    return parent === '' ? key : `${parent}.${key}`;
}

function isPlainObject(value) {
    const proto = Object.getPrototypeOf(value);
    return proto === Object.prototype || proto === null;
}

/**
 * The JSON of a value of `doc.data()`. `where` names the document, `field` the place in it;
 * `stats.nonFinite` counts the numbers written as null.
 */
function encodeValue(value, where, field, stats) {
    const fail = (what) => {
        throw new Error(`${where}: field ${field === '' ? '(document)' : field}: ${what}`);
    };
    if (value === null || typeof value === 'string' || typeof value === 'boolean') return value;
    if (typeof value === 'number') {
        if (Number.isFinite(value)) return value;
        stats.nonFinite += 1;
        return null;
    }
    if (typeof value !== 'object') fail(`a ${typeof value} value cannot be exported`);
    if (value instanceof Timestamp) return { [TS_KEY]: value.toDate().toISOString() };
    if (Array.isArray(value)) return value.map((item, i) => encodeValue(item, where, fieldName(field, i), stats));
    if (!isPlainObject(value)) {
        const type = (value.constructor && value.constructor.name) || 'object';
        fail(`a ${type} value cannot be exported`);
    }
    const keys = Object.keys(value);
    if (keys.length === 1 && keys[0] === TS_KEY && typeof value[TS_KEY] === 'string') {
        fail(`a map whose only key is ${TS_KEY} would be read as a timestamp`);
    }
    const out = {};
    for (const key of keys) out[key] = encodeValue(value[key], where, fieldName(field, key), stats);
    return out;
}

/** Refuses a target inside the repository working tree (symlinks resolved). */
function refuseInsideRepository(target) {
    let dir;
    try {
        dir = fs.realpathSync(path.dirname(target));
    } catch {
        throw new Refusal(`the directory of ${target} does not exist`);
    }
    const repository = fs.realpathSync(REPOSITORY);
    const rel = path.relative(repository, dir);
    const outside = rel === '..' || rel.startsWith(`..${path.sep}`) || path.isAbsolute(rel);
    if (!outside) {
        throw new Refusal(`${target} is inside the repository; the export holds push tokens, write it outside (e.g. ${path.dirname(repository)})`);
    }
}

/**
 * Writes the export of every collection of `COLLECTIONS` in `db` to `file`. Returns
 * `{ counts, documents, nonFinite, notExported }`; `log` gets the printed lines.
 */
async function exportFirestore(db, file, { now = new Date(), pageSize = PAGE_SIZE, log = console.log } = {}) {
    const target = path.resolve(file);
    refuseInsideRepository(target);
    if (fs.existsSync(target)) throw new Refusal(`${target} already exists; the export never overwrites a file`);

    const existing = (await db.listCollections()).map((c) => c.id);
    const notExported = existing.filter((id) => !COLLECTIONS.includes(id)).sort();

    let fd;
    try {
        fd = fs.openSync(target, 'wx', 0o600);
    } catch (error) {
        if (error.code === 'EEXIST') throw new Refusal(`${target} already exists; the export never overwrites a file`);
        throw error;
    }
    const stats = { nonFinite: 0 };
    const counts = {};
    let documents = 0;
    let done = false;
    const writeLine = (object) => fs.writeSync(fd, `${JSON.stringify(object)}\n`);
    try {
        writeLine({ format: FORMAT, exportedAt: now.toISOString(), collections: COLLECTIONS });
        for (const collection of COLLECTIONS) {
            let count = 0;
            let after = null;
            for (;;) {
                let query = SOURCES[collection](db).orderBy(FieldPath.documentId()).limit(pageSize);
                if (after) query = query.startAfter(after);
                const page = await query.get();
                for (const doc of page.docs) {
                    const docPath = `${collection}/${doc.id}`;
                    writeLine({ path: docPath, data: encodeValue(doc.data(), docPath, '', stats) });
                    count += 1;
                }
                if (page.docs.length < pageSize) break;
                const last = page.docs[page.docs.length - 1];
                if (after && last.id === after.id) throw new Error(`${collection}: paging does not move forward`);
                after = last;
            }
            counts[collection] = count;
            documents += count;
            log(`${collection}: ${count}`);
        }
        writeLine({ end: true, documents, counts });
        fs.fsyncSync(fd);
        done = true;
    } finally {
        fs.closeSync(fd);
        if (!done) fs.rmSync(target, { force: true });
    }
    log(`Total: ${documents} documents -> ${target}`);
    log(`Non-finite numbers written as null: ${stats.nonFinite}`);
    log(`Not exported (in Firestore, not in the list): ${notExported.length ? notExported.join(', ') : 'none'}`);
    return { counts, documents, nonFinite: stats.nonFinite, notExported };
}

async function main(argv) {
    if (argv.length !== 1 || argv[0].startsWith('-')) {
        console.error('Usage: node scripts/export-firestore.js <file.jsonl>   (a new file outside the repository)');
        return 2;
    }
    require('dotenv').config();
    const { initializeFirebaseAdmin } = require('../backend/firebase-admin-init');
    const { db } = initializeFirebaseAdmin();
    try {
        await exportFirestore(db, argv[0]);
    } catch (error) {
        console.error(`export-firestore: ${error.message}`);
        return error instanceof Refusal ? 2 : 1;
    }
    console.log('The file holds push tokens: delete it once the import is checked (STORAGE.md, "Moving the data").');
    return 0;
}

if (require.main === module) {
    main(process.argv.slice(2))
        .then((code) => process.exit(code))
        .catch((error) => {
            console.error(`export-firestore failed: ${error.message}`);
            process.exit(1);
        });
}

module.exports = { exportFirestore, encodeValue, COLLECTIONS, FORMAT, PAGE_SIZE, Refusal };
