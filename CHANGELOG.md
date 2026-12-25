# Changelog

## Unreleased

### A public Wi-Fi is still a LAN: the inbound rules cover every profile and stop at the subnet (ADR-0007)

- `ensure_rules` now adds the three inbound rules as
  `profile=any remoteip=localsubnet`, under the new name `Quire-LAN-sync-lan`.
  Windows marks most home Wi-Fi networks **public** until someone changes it,
  and the previous `profile=private` rules matched nothing there: the sockets
  bound, `wf.msc` showed the rules, and every hello/snapshot from the phone was
  dropped. `remoteip=localsubnet` keeps the rule to devices on this LAN.
- The name moved with the scope on purpose. The old presence check looked only
  for the name and the port, so a machine carrying the private-only rules was
  never asked to add a rule that could work on its public network. Existing
  private rules are left in place — harmless, and a failed upgrade must not
  leave the machine with no rules at all.
- `connect` names WSAEACCES (`os error 10013`) for what it is: a local firewall
  or security application refusing the socket, not the peer refusing the
  connection. The raw number sent the first field session looking at the phone.

### A device is not its own peer

- `engine::drop_self` removes the row carrying this device's own id from a peer
  book. A self row is a round that merges the workspace with itself; its
  `ApplyRemote` refreshes `last_seen`, so the self-loop keeps itself fresh and
  runs once a minute forever. A real desktop book was doing exactly that while
  the phone — the device the user was waiting for — never appeared.
- Both shells filter the book through `drop_self` before reading or dialling it,
  and `sync_note_device` refuses to record this device's own id. A row already
  on disk disappears the next time the book is written.

### `user_version` is not a receipt: a file that claims to be current and is not gets repaired or refused (ADR-0004)

- `ensure_current` now ends with a **repair + verify** pass, so it runs on every
  open rather than only when a step is pending. A library sitting at
  `CURRENT_VERSION` while missing what that version implies is replayed through
  the idempotent steps that own the missing objects, and then checked against
  `check_schema` — which **was already written for exactly this** (it lists
  `search_pages` / `search_blocks` and says a file reaching the current version
  without them is one whose upgrade did not run) but was **never called from
  production code**, only from its own tests.
- The observable failure this fixes, found on a real desktop library:
  `apply` maintains the FTS mirror **inside the same transaction** as the rows it
  indexes (ADR-0014), so a missing `search_pages` made every single write fail
  with `no such table: search_pages` and roll the whole batch back. A library
  with no search index therefore saved **nothing at all** — not notes, not
  window size, not `sync.device-id` — while opening normally, passing
  `integrity_check`, and reporting a healthy schema version.
- Only steps whose SQL is `CREATE ... IF NOT EXISTS` and nothing else are
  replayable, and they are listed explicitly in `REPLAYABLE` with the objects
  they own. An `ALTER TABLE ADD COLUMN` is not idempotent, and re-running it
  against a library that already has the column is the one way this could make
  things worse — so a step has to be named before it can be replayed.
- The repair runs the step's own backfill, so a repaired library **indexes the
  rows it already held** rather than starting with an empty index.
- What cannot be repaired is now **refused at open** rather than handed out
  broken. Both outcomes are honest; a file that opens and then refuses every
  write is neither.

### A delete is reversible: 回收站 as a tombstone (ADR-0003)

- `org::Note` and `org::Task` each gain `deleted_at: Option<i64>` — the instant the
  row went into 回收站, `None` while it is live. **A tombstone on the row, not a
  second table**: trashing is an ordinary `UpdateNote` / `UpdateTask` that stamps
  the field, restoring is one that clears it, and *purging* is the `DeleteNote` /
  `DeleteTask` that already existed. The change stream, the store, the merge and the
  undo step are therefore all exactly what they were, and a delete still costs the
  one Ctrl+Z it always cost.
- Migration **29** adds the two nullable columns behind the same
  `pragma_table_info` guard, on the two tables whose rows a user deletes by hand.
  **No backfill on purpose**: a row that predates the column is a live row, which is
  what `NULL` already says, where a `DEFAULT 0` would have put a whole library in the
  bin on the first launch after the upgrade. `CURRENT_VERSION` 28 → 29.
- `OrganizerCatalog` keeps **both halves** — `notes` / `tasks` are unchanged — and
  gains `live_notes` / `trashed_notes` / `live_tasks` / `trashed_tasks`. The drawing
  paths ask the first of each pair; the write paths (`tasks_in`, and the list delete
  that moves the rows it holds) deliberately keep seeing everything, because a write
  that could not see a tombstone would step on it.
- `SNote.deleted_at` / `STask.deleted_at` on the wire, `#[serde(default)]`, and read
  back as "live" when absent — the same reading the column gives `NULL`.
- **`SNAPSHOT_VERSION` 2 → 3.** Unlike the uuid next door — where the field was
  additive and a defaulted value was honest — a tombstone a peer drops is not
  *missing*, it is **wrong**: the merge would read the row as an ordinary remote edit
  and resurrect what the user deleted. So the exact-equality gate closes again, and
  the shell family is updated together.
- Four tests: the catalog's two halves
  (`a_tombstone_splits_the_catalog_without_dropping_a_row`), the one-step trash and
  purge (`trashing_is_an_update_and_only_the_purge_is_a_delete`), the merge
  (`a_tombstone_travels_with_the_row_it_belongs_to`), and the v29 step — which also
  pins that the upgrade bins nothing.
- This is the layer the shells' own notes kept naming ("a real 回收站 needs soft
  delete in `quire-core` — a column, the store, the merge"); the two bins' screens
  are the shells' slices and land on this rev.

### A note can reference a note (ADR-0001)

- `org::Note` gains `ref_note: Option<NoteId>`: the note this one comments on,
  `None` for an ordinary note. A **dangling** id is tolerated — the read side folds
  it to "an ordinary note" — so deleting a parent never deletes its comments and
  never fails either. No foreign key; the `blocks.page_ref` rule.
- Migration **27** adds `notes.ref_note` behind the `pragma_table_info` guard, so a
  file that already has the column converges instead of erroring. `CURRENT_VERSION`
  26 → 27. Nullable, not `DEFAULT 0`: an ordinary note has no ref at all.
- `SNote.ref_note` on the sync wire, and the merge's renumber pass now builds a
  `note_map` so a comment follows the parent it answers when that parent is
  renumbered. A ref to a note that did not survive is passed through unchanged.
- No new commands: `CreateNote` / `UpdateNote` / `DeleteNote` already carry the
  whole row, so undo and redo replay the ref for free.

### The organizer gains a 唯一 ID (ADR-0002)

- `org::Note` and `org::Task` each gain `uuid: String`: 32 lowercase hex
  characters, minted once by `core::organizer::new_uuid` and never re-minted. It is
  what the shells hand to an AI and what a batch instruction addresses a row by —
  `id` cannot serve, because it is a per-device `max + 1` watermark that a sync
  *renumbers*.
- `new_uuid` is dependency-free: `RandomState`'s OS-seeded hasher over a running
  nonce and the wall clock, two of them so the value is 128 bits. A clock alone is
  exactly the collision the column exists to avoid — two devices that sync mint
  rows in the same millisecond routinely.
- Migration **28** adds `notes.uuid` and `tasks.uuid` behind the same
  `pragma_table_info` guard, and **backfills** every row that predates it with
  `lower(hex(randomblob(16)))` — SQLite's own CSPRNG, so no row is left without an
  identity and this crate needs no RNG of its own. `CURRENT_VERSION` 27 → 28.
- `SNote.uuid` / `STask.uuid` on the wire, `#[serde(default)]` and **no snapshot
  version bump**: the field is additive, so a peer at the previous rev goes on
  syncing and sends no `uuid` (which reads as blank) instead of being locked out.
- `merge` collapses the identity **before** the three-way decision, by the row's id:
  a blank adopts the other side's known value; two real values for one row are two
  independent backfills and the smaller wins, so the two peers agree on the
  survivor; a row neither side named is minted on arrival. Without this pass a uuid
  only one side carried would read as a whole-row edit — a logged conflict, or with
  no shadow a renumber, which duplicates the row instead of merging it.
- No new commands: every organizer command carries the whole row, so the identity
  rides an edit, an undo and a redo for free.
