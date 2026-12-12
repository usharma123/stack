---- MODULE Store ----
\* One store entry (one key), the installs racing to create it, the commands leasing it to use it,
\* and the collection that removes it once no one has used it: src/runtime/store.rs.
EXTENDS Naturals, FiniteSets
CONSTANTS Installers, Users, Faults

ASSUME Faults \subseteq {"SkipHash", "NoLock", "NoRecheck", "ReleaseBeforeSeal", "NoSweep",
                         "LookupIgnoresSeal", "LookupIgnoresLock", "VerifyTrustsReceipt",
                         "GcIgnoresLease", "GcIgnoresEntryLock", "GcNoRecheckFresh"}

VARIABLES
    pc,          \* each install's step
    holder,      \* who holds the entry's flock (0: no one)
    stage,       \* each install's stage (a hidden sibling of the entry): "none", "partial"
                 \* (downloading, unpacking), "sealed" (read-only below its top directory, manifest
                 \* and receipt written; the top is sealed after the rename, under the lock)
    dl,          \* what each install downloaded: "none", "good", "bad" (fails the size or digest in stack.lock)
    entry,       \* what was published at the entry's path: "absent", "valid", "bad" (unpacked from a bad download)
    sealed,      \* the entry is sealed: top directory 0555, manifest and read-only receipt in it
                 \* (Rust's lookup checks the directory and receipt, not the manifest: see SKILL.md)
    changed,     \* the entry's content differs from its manifest (an edit after publication)
    extracted,   \* installs that unpacked an artifact
    tampered,    \* someone changed the entry (at most once)
    returnedUnsealed,       \* some lookup or verify handed out an entry that was not sealed
    verifiedChanged,        \* some verify handed out an entry whose content differs from its manifest
    lookupReturnedChanged,  \* some lookup handed out such an entry (allowed: see LookupMissesResealedEdit)
    killedSealing,          \* the entry was left unsealed by a kill: an install's between its rename
                            \* and its seal, or a collection's between unsealing it and its rename
    refusedHealthy,         \* some look refused an entry that is whole, unchanged and was not left by a kill
    userPc,      \* each command's step: "idle", "leased" (its shared lease taken, its lease file
                 \* touched, its lookup next), "using" (it found the entry and runs from it)
    fresh,       \* the entry was used within `UNUSED`: published, or its lease file touched, since
    gcPc,        \* the collection's step: "idle", "lockLease", "lockEntry", "recheck", "unsealed"
    gcHoldingLease,         \* the collection holds the entry's lease file exclusively
    gcHoldingEntry,         \* the collection holds the entry's lock exclusively
    removedWhileLeased,     \* the collection renamed the entry away while a command held its lease
    removedWhileFresh,      \* the collection began removing (unsealed) a sealed entry used within UNUSED
    gcSawIdle,              \* the collection's recheck found the entry sealed and aged out
    reclaimed               \* the collection removed a sealed, aged-out entry at least once

vars == <<pc, holder, stage, dl, entry, sealed, changed, extracted, tampered,
          returnedUnsealed, verifiedChanged, lookupReturnedChanged, killedSealing, refusedHealthy,
          userPc, fresh, gcPc, gcHoldingLease, gcHoldingEntry, removedWhileLeased, removedWhileFresh,
          gcSawIdle, reclaimed>>
verdicts == <<returnedUnsealed, verifiedChanged, lookupReturnedChanged, refusedHealthy>>
\* What the installs' and readers' steps leave alone.
gcVars == <<userPc, fresh, gcPc, gcHoldingLease, gcHoldingEntry, removedWhileLeased,
            removedWhileFresh, gcSawIdle, reclaimed>>

Live == {"check", "wantlock", "recheck", "download", "seal", "publish", "sealing"}
Building == {"seal", "publish"}

Init ==
    /\ pc = [i \in Installers |-> "check"]
    /\ holder = 0
    /\ stage = [i \in Installers |-> "none"]
    /\ dl = [i \in Installers |-> "none"]
    /\ entry = "absent"
    /\ sealed = FALSE
    /\ changed = FALSE
    /\ extracted = {}
    /\ tampered = FALSE
    /\ returnedUnsealed = FALSE
    /\ verifiedChanged = FALSE
    /\ lookupReturnedChanged = FALSE
    /\ killedSealing = FALSE
    /\ refusedHealthy = FALSE
    /\ userPc = [u \in Users |-> "idle"]
    /\ fresh = FALSE
    /\ gcPc = "idle"
    /\ gcHoldingLease = FALSE
    /\ gcHoldingEntry = FALSE
    /\ removedWhileLeased = FALSE
    /\ removedWhileFresh = FALSE
    /\ gcSawIdle = FALSE
    /\ reclaimed = FALSE

\* The commands holding the entry's lease file shared.
LeaseHolders == {u \in Users : userPc[u] \in {"leased", "using"}}

\* `Store::lookup`: a real directory sealed 0555, with a read-only regular receipt naming this key
\* and identity. Walks nothing, so an edit resealed by the owner passes. "LookupIgnoresSeal"
\* accepts whatever directory is there.
LookupAccepts == entry # "absent" /\ (sealed \/ "LookupIgnoresSeal" \in Faults)

\* `Store::verify`: lookup, then the tree against the manifest. A tree unpacked from a bad
\* download has its own manifest, so only the install's check of the download keeps it out.
\* "VerifyTrustsReceipt" stops at lookup.
VerifyAccepts == LookupAccepts /\ (~changed \/ "VerifyTrustsReceipt" \in Faults)

\* `probe_lock` in `look`, for a reader without the lock: an unsealed entry whose lock an install
\* holds is between that install's rename and its seal, so not there yet; one whose lock a
\* collection holds is being removed, so not there any more. "LookupIgnoresLock" refuses it like
\* any other unsealed entry.
Publishing == entry # "absent" /\ ~sealed /\ (holder # 0 \/ gcHoldingEntry) /\ "LookupIgnoresLock" \notin Faults

\* What only a look that refuses it wrongly could refuse: whole, unchanged, and not left by a kill.
Healthy == entry = "valid" /\ ~changed /\ ~killedSealing

\* A lookup's or a verify's verdict, recorded; `held` says the looker holds the lock (an install's
\* second look), so `Publishing` does not apply.
Looked(held) ==
    /\ returnedUnsealed' = (returnedUnsealed \/ (LookupAccepts /\ ~sealed))
    /\ lookupReturnedChanged' = (lookupReturnedChanged \/ (LookupAccepts /\ changed))
    /\ refusedHealthy' = (refusedHealthy \/ (~LookupAccepts /\ (held \/ ~Publishing) /\ Healthy))
    /\ UNCHANGED verifiedChanged
Verified ==
    /\ returnedUnsealed' = (returnedUnsealed \/ (VerifyAccepts /\ ~sealed))
    /\ verifiedChanged' = (verifiedChanged \/ (VerifyAccepts /\ changed))
    /\ refusedHealthy' = (refusedHealthy \/ (~VerifyAccepts /\ ~Publishing /\ Healthy))
    /\ UNCHANGED lookupReturnedChanged

Release(i) == holder' = IF holder = i THEN 0 ELSE holder

\* `Store::install`'s first look (`Check::Lookup`), without the lock: an entry being published
\* is not there yet.
Check(i) ==
    /\ pc[i] = "check"
    /\ pc' = [pc EXCEPT ![i] = IF LookupAccepts THEN "done"
                               ELSE IF entry = "absent" \/ Publishing THEN "wantlock" ELSE "failed"]
    /\ Looked(FALSE)
    /\ UNCHANGED <<holder, stage, dl, entry, sealed, changed, extracted, tampered, killedSealing, gcVars>>

\* `lock.lock_exclusive()` on <tool>/<version>/.lock-<entry>, which waits for a collection holding
\* it too. "NoLock" takes nothing.
Lock(i) ==
    /\ pc[i] = "wantlock"
    /\ IF "NoLock" \in Faults THEN UNCHANGED holder ELSE holder = 0 /\ ~gcHoldingEntry /\ holder' = i
    /\ pc' = [pc EXCEPT ![i] = "recheck"]
    /\ UNCHANGED <<stage, dl, entry, sealed, changed, extracted, tampered, verdicts, killedSealing, gcVars>>

\* The look under the lock; then `sweep` of the entry's directory and `Scratch::new` for the
\* stage. "NoRecheck" goes straight to building; "NoSweep" leaves what dead installs staged.
Recheck(i) ==
    /\ pc[i] = "recheck"
    /\ IF "NoRecheck" \notin Faults /\ entry # "absent"
       THEN /\ pc' = [pc EXCEPT ![i] = IF LookupAccepts THEN "done" ELSE "failed"]
            /\ Looked(TRUE)
            /\ Release(i)
            /\ UNCHANGED stage
       ELSE /\ pc' = [pc EXCEPT ![i] = "download"]
            /\ stage' = [j \in Installers |->
                           IF j = i THEN "partial"
                           ELSE IF pc[j] = "dead" /\ "NoSweep" \notin Faults THEN "none"
                           ELSE stage[j]]
            /\ UNCHANGED <<holder, verdicts>>
    /\ UNCHANGED <<dl, entry, sealed, changed, extracted, tampered, killedSealing, gcVars>>

\* `fetch::download` checks the size and digest before `Extractor::add` unpacks a byte; a bad
\* download fails the install and its stage is removed. "SkipHash" unpacks it anyway.
Download(i) ==
    /\ pc[i] = "download"
    /\ \E got \in {"good", "bad"}:
         /\ dl' = [dl EXCEPT ![i] = got]
         /\ IF got = "bad" /\ "SkipHash" \notin Faults
            THEN /\ pc' = [pc EXCEPT ![i] = "failed"]
                 /\ stage' = [stage EXCEPT ![i] = "none"]
                 /\ Release(i)
                 /\ UNCHANGED extracted
            ELSE /\ pc' = [pc EXCEPT ![i] = "seal"]
                 /\ extracted' = extracted \cup {i}
                 /\ UNCHANGED <<stage, holder>>
    /\ UNCHANGED <<entry, sealed, changed, tampered, verdicts, killedSealing, gcVars>>

\* `seal`, `manifest` and `write_sealed` (manifest, then the flushed receipt), all in the stage;
\* its top directory stays writable for the rename (macOS before 26 asks for write access to a
\* directory renamed even within its parent).
Seal(i) ==
    /\ pc[i] = "seal"
    /\ stage' = [stage EXCEPT ![i] = "sealed"]
    /\ pc' = [pc EXCEPT ![i] = "publish"]
    /\ UNCHANGED <<holder, dl, entry, sealed, changed, extracted, tampered, verdicts, killedSealing, gcVars>>

\* `fs::rename(stage, entry)` within the entry's directory: fails onto an entry already there (a
\* non-empty directory). The entry is at its name, its top directory not sealed yet, the lock
\* still held; just made, it is fresh (its directory's change time is now). "ReleaseBeforeSeal"
\* drops the lock here.
Publish(i) ==
    /\ pc[i] = "publish"
    /\ IF entry = "absent"
       THEN /\ entry' = IF dl[i] = "bad" THEN "bad" ELSE "valid"
            /\ sealed' = FALSE
            /\ fresh' = TRUE
            /\ pc' = [pc EXCEPT ![i] = "sealing"]
            /\ IF "ReleaseBeforeSeal" \in Faults THEN Release(i) ELSE UNCHANGED holder
       ELSE /\ pc' = [pc EXCEPT ![i] = "failed"]
            /\ Release(i)
            /\ UNCHANGED <<entry, sealed, fresh>>
    /\ stage' = [stage EXCEPT ![i] = "none"]
    /\ UNCHANGED <<dl, changed, extracted, tampered, verdicts, killedSealing>>
    /\ UNCHANGED <<userPc, gcPc, gcHoldingLease, gcHoldingEntry, removedWhileLeased, removedWhileFresh,
                   gcSawIdle, reclaimed>>

\* The entry's top directory chmod-ed `0o555` and flushed, under the lock.
SealTop(i) ==
    /\ pc[i] = "sealing"
    /\ sealed' = TRUE
    /\ pc' = [pc EXCEPT ![i] = "done"]
    /\ UNCHANGED <<holder, stage, dl, entry, changed, extracted, tampered, verdicts, killedSealing, gcVars>>

\* An install that returned drops its lock.
Finish(i) ==
    /\ pc[i] = "done"
    /\ holder = i
    /\ Release(i)
    /\ UNCHANGED <<pc, stage, dl, entry, sealed, changed, extracted, tampered, verdicts, killedSealing, gcVars>>

\* A kill: the kernel releases its flock; its stage stays where it was, and an entry it renamed
\* but did not seal stays unsealed (refused from then on).
Crash(i) ==
    /\ pc[i] \in Live
    /\ pc' = [pc EXCEPT ![i] = "dead"]
    /\ Release(i)
    /\ killedSealing' = (killedSealing \/ pc[i] = "sealing")
    /\ UNCHANGED <<stage, dl, entry, sealed, changed, extracted, tampered, verdicts, gcVars>>

\* The user who owns the store makes the entry writable, changes a file, and seals it again or
\* leaves it writable.
Tamper ==
    /\ ~tampered
    /\ entry # "absent"
    /\ \E resealed \in BOOLEAN : sealed' = (sealed /\ resealed)
    /\ changed' = TRUE
    /\ tampered' = TRUE
    /\ UNCHANGED <<pc, holder, stage, dl, entry, extracted, verdicts, killedSealing, gcVars>>

\* `Store::lookup` or `Store::verify` by anyone, at any time.
Read ==
    /\ entry # "absent"
    /\ Looked(FALSE) \/ Verified
    /\ UNCHANGED <<pc, holder, stage, dl, entry, sealed, changed, extracted, tampered, killedSealing, gcVars>>

\* The installs' and readers' variables, for the steps of commands and the collection.
storeVars == <<pc, holder, stage, dl, changed, extracted, tampered, verdicts>>

\* `Store::lease`, its first half: the entry's lease file (`.lease-<entry>`, beside it) opened and
\* locked shared, which waits for a collection holding it, and touched (at most once an hour: the
\* model's `fresh` is "within UNUSED", which a touch an hour old still is).
UserLease(u) ==
    /\ userPc[u] = "idle"
    /\ ~gcHoldingLease
    /\ userPc' = [userPc EXCEPT ![u] = "leased"]
    /\ fresh' = TRUE
    /\ UNCHANGED <<storeVars, entry, sealed, killedSealing, gcPc, gcHoldingLease, gcHoldingEntry,
                   removedWhileLeased, removedWhileFresh, gcSawIdle, reclaimed>>

\* Its second half: `Store::lookup` under the lease. Found, the command runs from the entry and
\* keeps the lease until it exits; not there (or refused), the lease is dropped.
UserLookup(u) ==
    /\ userPc[u] = "leased"
    /\ userPc' = [userPc EXCEPT ![u] = IF LookupAccepts THEN "using" ELSE "idle"]
    /\ Looked(FALSE)
    /\ UNCHANGED <<pc, holder, stage, dl, changed, extracted, tampered, entry, sealed, killedSealing,
                   fresh, gcPc, gcHoldingLease, gcHoldingEntry, removedWhileLeased, removedWhileFresh,
                   gcSawIdle, reclaimed>>

\* The command exits (or is killed): the kernel drops its lease.
UserRelease(u) ==
    /\ userPc[u] = "using"
    /\ userPc' = [userPc EXCEPT ![u] = "idle"]
    /\ UNCHANGED <<storeVars, entry, sealed, killedSealing, fresh, gcPc, gcHoldingLease,
                   gcHoldingEntry, removedWhileLeased, removedWhileFresh, gcSawIdle, reclaimed>>

\* `UNUSED` (14 days) passes with no publication and no touch.
AgeOut ==
    /\ fresh
    /\ fresh' = FALSE
    /\ UNCHANGED <<storeVars, entry, sealed, killedSealing, userPc, gcPc, gcHoldingLease,
                   gcHoldingEntry, removedWhileLeased, removedWhileFresh, gcSawIdle, reclaimed>>

\* What the collection's first look and its recheck under both locks accept: the entry is idle
\* (unused for UNUSED), or unsealed, which no look hands out, so no command can be running from
\* it that does not also hold its lease. Unreferenced by any checkout is assumed: a referenced
\* entry is never considered.
Idle == ~fresh \/ ~sealed

\* `Store::collect`'s first look, without locks.
GcScan ==
    /\ gcPc = "idle"
    /\ entry # "absent"
    /\ Idle
    /\ gcPc' = "lockLease"
    /\ UNCHANGED <<storeVars, entry, sealed, killedSealing, userPc, fresh, gcHoldingLease,
                   gcHoldingEntry, removedWhileLeased, removedWhileFresh, gcSawIdle, reclaimed>>

\* `try_lock_exclusive` on the lease file: fails while any command holds it shared, and the
\* collection moves on. "GcIgnoresLease" goes on without it.
GcTryLease ==
    /\ gcPc = "lockLease"
    /\ IF "GcIgnoresLease" \in Faults
       THEN gcPc' = "lockEntry" /\ UNCHANGED gcHoldingLease
       ELSE IF LeaseHolders = {}
            THEN gcPc' = "lockEntry" /\ gcHoldingLease' = TRUE
            ELSE gcPc' = "idle" /\ UNCHANGED gcHoldingLease
    /\ UNCHANGED <<storeVars, entry, sealed, killedSealing, userPc, fresh, gcHoldingEntry,
                   removedWhileLeased, removedWhileFresh, gcSawIdle, reclaimed>>

\* `try_lock_exclusive` on the entry's lock: fails while an install holds it. "GcIgnoresEntryLock"
\* goes on without it.
GcTryEntryLock ==
    /\ gcPc = "lockEntry"
    /\ IF "GcIgnoresEntryLock" \in Faults
       THEN gcPc' = "recheck" /\ UNCHANGED <<gcHoldingLease, gcHoldingEntry>>
       ELSE IF holder = 0
            THEN gcPc' = "recheck" /\ gcHoldingEntry' = TRUE /\ UNCHANGED gcHoldingLease
            ELSE gcPc' = "idle" /\ gcHoldingLease' = FALSE /\ UNCHANGED gcHoldingEntry
    /\ UNCHANGED <<storeVars, entry, sealed, killedSealing, userPc, fresh, removedWhileLeased,
                   removedWhileFresh, gcSawIdle, reclaimed>>

\* The look again under both locks: an entry used since the first look (a command that leased,
\* touched and exited in between) is kept. Otherwise `remove_locked` makes the top directory
\* writable for the rename (macOS before 26), so the entry is unsealed from here.
\* "GcNoRecheckFresh" goes on without looking.
GcRecheck ==
    /\ gcPc = "recheck"
    /\ IF Idle \/ "GcNoRecheckFresh" \in Faults
       THEN /\ gcPc' = "unsealed"
            /\ sealed' = FALSE
            /\ removedWhileFresh' = (removedWhileFresh \/ (fresh /\ sealed))
            /\ gcSawIdle' = (sealed /\ ~fresh)
            /\ UNCHANGED <<gcHoldingLease, gcHoldingEntry>>
       ELSE /\ gcPc' = "idle"
            /\ gcHoldingLease' = FALSE
            /\ gcHoldingEntry' = FALSE
            /\ UNCHANGED <<sealed, removedWhileFresh, gcSawIdle>>
    /\ UNCHANGED <<storeVars, entry, killedSealing, userPc, fresh, removedWhileLeased, reclaimed>>

\* The rename to `.trash-…`, then the deletion and both locks dropped. A new entry may be
\* installed after it: its extraction is the first of a new entry. `reclaimed` records the
\* removal of an entry the recheck found sealed and aged out, not one left unsealed by a kill.
GcRename ==
    /\ gcPc = "unsealed"
    /\ entry' = "absent"
    /\ sealed' = FALSE
    /\ changed' = FALSE
    /\ killedSealing' = FALSE
    /\ extracted' = {}
    /\ removedWhileLeased' = (removedWhileLeased \/ LeaseHolders # {})
    /\ reclaimed' = (reclaimed \/ gcSawIdle)
    /\ gcSawIdle' = FALSE
    /\ gcPc' = "idle"
    /\ gcHoldingLease' = FALSE
    /\ gcHoldingEntry' = FALSE
    /\ UNCHANGED <<pc, holder, stage, dl, tampered, verdicts, userPc, fresh, removedWhileFresh>>

\* A kill of the collection: the kernel drops its locks. Killed after unsealing, it leaves the
\* entry unsealed with no lock held, which every look refuses until a later collection removes it.
GcCrash ==
    /\ gcPc # "idle"
    /\ gcPc' = "idle"
    /\ gcHoldingLease' = FALSE
    /\ gcHoldingEntry' = FALSE
    /\ killedSealing' = (killedSealing \/ gcPc = "unsealed")
    /\ gcSawIdle' = FALSE
    /\ UNCHANGED <<storeVars, entry, sealed, userPc, fresh, removedWhileLeased, removedWhileFresh,
                   reclaimed>>

\* Every install has returned, failed or died and no lock is held: the behavior may stop here.
\* Anything else that cannot move is a deadlock TLC reports.
Terminated ==
    /\ \A i \in Installers : pc[i] \in {"done", "failed", "dead"}
    /\ holder = 0
    /\ ~gcHoldingLease /\ ~gcHoldingEntry
    /\ UNCHANGED vars

Next ==
    \/ \E i \in Installers: Check(i) \/ Lock(i) \/ Recheck(i) \/ Download(i) \/ Seal(i)
                             \/ Publish(i) \/ SealTop(i) \/ Finish(i) \/ Crash(i)
    \/ \E u \in Users: UserLease(u) \/ UserLookup(u) \/ UserRelease(u)
    \/ AgeOut
    \/ GcScan \/ GcTryLease \/ GcTryEntryLock \/ GcRecheck \/ GcRename \/ GcCrash
    \/ Tamper
    \/ Read
    \/ Terminated

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ pc \in [Installers -> Live \cup {"done", "failed", "dead"}]
    /\ holder \in Installers \cup {0}
    /\ stage \in [Installers -> {"none", "partial", "sealed"}]
    /\ entry \in {"absent", "valid", "bad"}
    /\ sealed \in BOOLEAN /\ changed \in BOOLEAN
    /\ userPc \in [Users -> {"idle", "leased", "using"}]
    /\ fresh \in BOOLEAN
    /\ gcPc \in {"idle", "lockLease", "lockEntry", "recheck", "unsealed"}
    /\ gcHoldingLease \in BOOLEAN /\ gcHoldingEntry \in BOOLEAN
    /\ gcSawIdle \in BOOLEAN /\ reclaimed \in BOOLEAN

\* Installs that did not die unpack at most once between them for each entry (a collection
\* removing it starts over): the others wait on the lock and find the entry.
LiveInstallsExtractOnce == Cardinality({i \in extracted : pc[i] # "dead"}) <= 1

\* Nothing that failed its size or digest check is ever published.
OnlyVerifiedDownloadsPublished == entry # "bad"

\* Whatever is published is whole, and sealed by the install that holds its lock before anyone
\* else can take that lock: until someone changes it, an entry at its path that is not sealed is
\* being sealed by its install, under the lock, or removed by a collection, under the lock, or
\* was left by one of them killed in that step.
NoPartialEntryPublished ==
    (entry # "absent" /\ ~changed /\ ~sealed) =>
        \/ killedSealing
        \/ \E i \in Installers : pc[i] = "sealing" /\ holder = i
        \/ gcPc = "unsealed" /\ gcHoldingEntry

\* No lookup or verify hands out an entry that is not sealed (partial, or made writable).
NoUnsealedEntryReturned == ~returnedUnsealed

\* No verify hands out an entry whose content differs from its manifest.
VerifiedEntriesAreUnchanged == ~verifiedChanged

\* No look refuses an entry that is whole and unchanged: one being published is not there yet,
\* never an error.
NoHealthyEntryRefused == ~refusedHealthy

\* While an install builds, under the lock, nothing a dead install staged is left.
DeadStagingSweptBeforeBuild ==
    \A i, j \in Installers : (i # j /\ pc[i] \in Building) => stage[j] = "none"

\* No collection removes an entry a command holds a lease on, or that a command is running from.
NeverRemovedWhileLeased ==
    /\ ~removedWhileLeased
    /\ \A u \in Users : userPc[u] = "using" => entry # "absent"

\* No collection starts removing a sealed entry used within UNUSED: not even one a command leased,
\* touched and let go of between the collection's first look and its locks.
NeverRemovedWhileFresh == ~removedWhileFresh

\* Witnesses (each config expects these violated, so the baseline is not vacuous): every install
\* returns the one entry; an install killed after unpacking is followed by one that succeeds; a
\* lookup hands out an entry its owner edited and sealed again (lookup's documented limit).
NotAllShareTheEntry == ~(\A i \in Installers : pc[i] = "done")
NoRecoveryAfterKill == ~(\E i, j \in Installers : pc[i] = "dead" /\ i \in extracted /\ pc[j] = "done" /\ j \in extracted)
LookupMissesResealedEdit == ~lookupReturnedChanged
\* A collection does remove a sealed entry no one has used for UNUSED (not only one a kill left
\* unsealed).
GcNeverReclaims == ~reclaimed
====
