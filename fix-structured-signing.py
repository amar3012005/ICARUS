#!/usr/bin/env python3
"""Fix ICARUS structured-save signing gaps in cli-lib.js."""

PATH = "crate/mneme-node/cli-lib.js"

with open(PATH, 'r') as f:
    content = f.read()

# Fix 1: saveStructuredMemory - add signing after insertLayered
old1 = """  const slotId = store.insertLayered(JSON.stringify(rec), vec, now.getTime(), LAYER_MEMORY);
  appendAuditEntry(cfg, org, 'insert', slotId, { source: 'save-memory-structured', sourceFile: opts.title || null });"""

new1 = """  const storedText = JSON.stringify(rec);
  const slotId = store.insertLayered(storedText, vec, now.getTime(), LAYER_MEMORY);
  if (signingEnabled(cfg)) signSlot(slotId, storedText, cfg, org);
  appendAuditEntry(cfg, org, 'insert', slotId, { source: 'save-memory-structured', sourceFile: opts.title || null });"""

if old1 in content:
    content = content.replace(old1, new1)
    print('Fix 1 applied: saveStructuredMemory signing')
else:
    print('Fix 1 NOT FOUND')

# Fix 2: updateStructuredMemory - add signing after update
old2 = """  const newSlot = store.update(slot, JSON.stringify(merged), vec, now, old.valid_from || now);
  // Real gap caught live: native update() removes the OLD slot from the id-index (so findById
  // correctly resolves to the new slot afterward) but does NOT rewrite the old slot's own stored
  // JSON text — it stays "is_latest":true forever, so plain recall()/bm25Search() (which scan
  // live slots directly, not the id-index) kept surfacing the stale pre-correction content
  // alongside the corrected version, both under the same memoryId. Flip it explicitly.
  if (old.is_latest !== false) {
    try { store.rewriteText(slot, JSON.stringify({ ...old, is_latest: false })); }
    catch (_) { /* best-effort — the correction itself already succeeded above either way */ }
  }
  appendAuditEntry(cfg, org, 'update', newSlot, { source: 'update-memory', sourceFile: null });"""

new2 = """  const newSlot = store.update(slot, JSON.stringify(merged), vec, now, old.valid_from || now);
  if (signingEnabled(cfg)) signSlot(newSlot, JSON.stringify(merged), cfg, org);
  // Real gap caught live: native update() removes the OLD slot from the id-index (so findById
  // correctly resolves to the new slot afterward) but does NOT rewrite the old slot's own stored
  // JSON text — it stays "is_latest":true forever, so plain recall()/bm25Search() (which scan
  // live slots directly, not the id-index) kept surfacing the stale pre-correction content
  // alongside the corrected version, both under the same memoryId. Flip it explicitly.
  if (old.is_latest !== false) {
    try { store.rewriteText(slot, JSON.stringify({ ...old, is_latest: false })); }
    catch (_) { /* best-effort — the correction itself already succeeded above either way */ }
  }
  appendAuditEntry(cfg, org, 'update', newSlot, { source: 'update-memory', sourceFile: null });"""

if old2 in content:
    content = content.replace(old2, new2)
    print('Fix 2 applied: updateStructuredMemory signing')
else:
    print('Fix 2 NOT FOUND')

# Fix 3: skillSave - add signing after insertLayered
old3 = """    const slotId = store.insertLayered(md, zero, Date.now(), LAYER_SKILL);
    appendAuditEntry(cfg, org, 'insert', slotId, { source: 'skill-save', sourceFile: `${slug}.md` });"""

new3 = """    const slotId = store.insertLayered(md, zero, Date.now(), LAYER_SKILL);
    if (signingEnabled(cfg)) signSlot(slotId, md, cfg, org);
    appendAuditEntry(cfg, org, 'insert', slotId, { source: 'skill-save', sourceFile: `${slug}.md` });"""

if old3 in content:
    content = content.replace(old3, new3)
    print('Fix 3 applied: skillSave signing')
else:
    print('Fix 3 NOT FOUND')

with open(PATH, 'w') as f:
    f.write(content)

print('Done. File written.')
