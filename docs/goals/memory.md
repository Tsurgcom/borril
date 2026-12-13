# Personal memory

## Goal

A personal agent remembers its user across visits, correctly, and forgets on request.

- Scope every memory, file, approval and artifact to its owner.
- Support deletion and export per user, and confirm that deletion also removes recall.
- Add provenance, consent and conflict handling before the model may write learned memory in a managed product.
- Add hybrid vector and keyword search to the vault, with expiry.
- Flush unsaved memory before compacting, and abort the compaction if the flush fails.

## Why

Memory is what makes a personal agent worth returning to, and also what can embarrass it: stale facts, leaked data, or a user who can't make it forget. Host truth must keep overriding whatever the agent remembers.

## Done when

- A fixture covers the first conversation, a return after a restart, updated host truth that overrides an old memory, recall of a stated preference, and reset and export.
- Deleting a user's data removes their recall and stored artifacts.
