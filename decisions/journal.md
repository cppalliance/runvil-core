# Journal recovery

The Host defines the meaning of a fact. Prompt replay requires typed answers and execution cutoffs, while an independent Host may only know that a Plugin accepted an attempt. Sharing a replay protocol would force one caller to invent evidence. The two journals share SQLite durability and locking but identify their own schemas.

A prompt fork can finish while its parent remains interrupted. A fresh recording checks every open row, and automatic abandonment rechecks the sole candidate under the writer lease. Explicit recovery selects a run by identity.

Fork preparation selects setup, sources and history in one snapshot. It reads the chosen prefix and only what it needs to locate and check the cutoff. A missing section can require searching all events. An unsafe cut can require reading ahead to the next safe point or the clean end. A partial read cannot verify the discarded history.

The Host prepares the prompt between writer leases. Finished runs are immutable. For unfinished runs, fork and resume compare the original run information, manifest metadata and last local stop position and ordinal when writing begins. A second stop at the same position can change replay without adding a record. A stale selection fails before live work so the Host can select again and rebuild setup.

A replayed call or render can affect sibling Packs of the same Plugin, even on failure. The Host decides whether the current implementation can reconstruct that state using winning Pack identities. Numeric installation positions only group Packs within one recording.

File commits acknowledge after SQLite synchronizes the WAL at FULL. This costs a sync per barrier, so a Host can group adjacent facts that become visible together. Combining an intent with its later outcome would lose the evidence needed after a crash. A checkpoint can remain busy after commit and must never cause an external retry.

Each stream admits one unfinished run. A worker retains its lease through commit even when the caller stops waiting. A stable submission or batch key resolves lost acknowledgments before a stale position can reject an identical retry. Reading and reacquiring recording never execute work. An unresolved attempt requires reconciliation or fresh review because a durable intent alone cannot establish what happened remotely.

Public snapshots and private state commit alongside the facts they describe. Subscribers page to a fixed position so continuing writes cannot move the end of a reconnect. Only the Host knows which information to disclose, which questions to expire and which conversation state is compatible after restart.
