// Makes real ICARUS stores for the tests of the standalone verifier.
//   node make_test_store.mjs ENGINE_DIR WORK_DIR
// ENGINE_DIR is crate/mneme-node with a built addon. WORK_DIR already holds keys made by
// `icarus init` in WORK_DIR/home. Prints the root fingerprint as the last line.
import { createRequire } from 'node:module';
import { cpSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const [engine, work] = process.argv.slice(2).map((p) => resolve(p));
const require = createRequire(join(engine, 'package.json'));
const { MnemeStore, KeyVault } = require(join(engine, 'native.js'));

const data = join(work, 'home', 'data');
const keys = join(work, 'home', 'keys');
const vector = (n) => Float32Array.from({ length: 8 }, (_, i) => ((n + i) % 7) / 7);
// The lock file is held while the store is open, and is not part of its content.
const copyStore = (name) =>
  cpSync(join(data, 'acme'), join(work, name, 'acme'), {
    recursive: true,
    filter: (source) => !source.endsWith('.lock'),
  });
const open = () => {
  const vault = KeyVault.open(keys, [data], false);
  const store = MnemeStore.open(data, 'acme', 8);
  store.attachVault(vault);
  return { vault, store };
};

// Writes with two edges kinds (inline and overflow), an update, a deletion and a key change to
// ML-DSA-87, so that every shape of record the engine writes is in the store.
let { vault, store } = open();
const slots = [];
for (let n = 0; n < 8; n++) {
  slots.push(store.insert(`Fact ${n}: the launch moved to Tuesday, ${'again '.repeat(n)}`, vector(n), 1000 + n));
}
for (let n = 1; n < 8; n++) store.addEdge(slots[0], slots[n], 1 + (n % 3), 10 * n);
store.addEdge(slots[1], slots[2], 2, 200);
store.delete(slots[3]);
store.update(slots[4], 'Fact 4, corrected: the launch is on Wednesday.', vector(4), 5000, 5000);
vault.rotateSigningKey('acme', 'ML-DSA-87');
store.attachVault(KeyVault.open(keys, [data], false));
store.insert('Signed with the newer key.', vector(9), 0);
store.auditCheckpoint();
store.flush();

// The anchor and a copy of the store before the last writes: an "older backup".
writeFileSync(join(work, 'anchor-early.json'), store.anchorExport());
copyStore('older');
store.insert('A later write, not in the older copy.', vector(10), 0);
store.flush();
writeFileSync(join(work, 'anchor.json'), store.anchorExport());
// A copy taken while the store is open: committed writes still in the write log.
store.insert('Written and not yet checkpointed.', vector(11), 0);
store.delete(slots[5]);
copyStore('open-copy');
store.flush();
console.log(JSON.parse(readFileSync(join(work, 'anchor.json'), 'utf8')).root);
