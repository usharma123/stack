---- MODULE Store ----
\* One store entry (one key) and the installs racing to create and use it: src/runtime/store.rs.
EXTENDS Naturals, FiniteSets
CONSTANTS Installers, Faults

ASSUME Faults \subseteq {"SkipHash", "NoLock", "NoRecheck", "SealAfterPublish", "NoSweep",
                         "LookupIgnoresSeal", "VerifyTrustsReceipt"}

VARIABLES
    pc,          \* each install's step
    holder,      \* who holds the entry's flock (0: no one)
    stage,       \* each install's stage (a hidden sibling of the entry): "none", "partial"
                 \* (downloading, unpacking), "sealed" (read-only, manifest and receipt written)
    dl,          \* what each install downloaded: "none", "good", "bad" (fails the size or digest in stack.lock)
    entry,       \* what was published at the entry's path: "absent", "valid", "bad" (unpacked from a bad download)
    sealed,      \* the entry is sealed: top directory 0555, manifest and read-only receipt in it
                 \* (Rust's lookup checks the directory and receipt, not the manifest: see SKILL.md)
    changed,     \* the entry's content differs from its manifest (an edit after publication)
    extracted,   \* installs that unpacked an artifact
    tampered,    \* someone changed the entry (at most once)
    returnedUnsealed,       \* some lookup or verify handed out an entry that was not sealed
    verifiedChanged,        \* some verify handed out an entry whose content differs from its manifest
    lookupReturnedChanged   \* some lookup handed out such an entry (allowed: see LookupMissesResealedEdit)

vars == <<pc, holder, stage, dl, entry, sealed, changed, extracted, tampered,
          returnedUnsealed, verifiedChanged, lookupReturnedChanged>>
verdicts == <<returnedUnsealed, verifiedChanged, lookupReturnedChanged>>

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

\* `Store::lookup`: a real directory sealed 0555, with a read-only regular receipt naming this key
\* and identity. Walks nothing, so an edit resealed by the owner passes. "LookupIgnoresSeal"
\* accepts whatever directory is there.
LookupAccepts == entry # "absent" /\ (sealed \/ "LookupIgnoresSeal" \in Faults)

\* `Store::verify`: lookup, then the tree against the manifest. A tree unpacked from a bad
\* download has its own manifest, so only the install's check of the download keeps it out.
\* "VerifyTrustsReceipt" stops at lookup.
VerifyAccepts == LookupAccepts /\ (~changed \/ "VerifyTrustsReceipt" \in Faults)

\* A lookup's or a verify's verdict, recorded.
Looked ==
    /\ returnedUnsealed' = (returnedUnsealed \/ (LookupAccepts /\ ~sealed))
    /\ lookupReturnedChanged' = (lookupReturnedChanged \/ (LookupAccepts /\ changed))
    /\ UNCHANGED verifiedChanged
Verified ==
    /\ returnedUnsealed' = (returnedUnsealed \/ (VerifyAccepts /\ ~sealed))
    /\ verifiedChanged' = (verifiedChanged \/ (VerifyAccepts /\ changed))
    /\ UNCHANGED lookupReturnedChanged

Release(i) == holder' = IF holder = i THEN 0 ELSE holder

\* `Store::install`'s first look (`Check::Lookup`), without the lock.
Check(i) ==
    /\ pc[i] = "check"
    /\ pc' = [pc EXCEPT ![i] = IF LookupAccepts THEN "done" ELSE IF entry = "absent" THEN "wantlock" ELSE "failed"]
    /\ Looked
    /\ UNCHANGED <<holder, stage, dl, entry, sealed, changed, extracted, tampered>>

\* `lock.lock_exclusive()` on <tool>/<version>/.lock-<entry>. "NoLock" takes nothing.
Lock(i) ==
    /\ pc[i] = "wantlock"
    /\ IF "NoLock" \in Faults THEN UNCHANGED holder ELSE holder = 0 /\ holder' = i
    /\ pc' = [pc EXCEPT ![i] = "recheck"]
    /\ UNCHANGED <<stage, dl, entry, sealed, changed, extracted, tampered, verdicts>>

\* The look under the lock; then `sweep` of the entry's directory and `Scratch::new` for the
\* stage. "NoRecheck" goes straight to building; "NoSweep" leaves what dead installs staged.
Recheck(i) ==
    /\ pc[i] = "recheck"
    /\ IF "NoRecheck" \notin Faults /\ entry # "absent"
       THEN /\ pc' = [pc EXCEPT ![i] = IF LookupAccepts THEN "done" ELSE "failed"]
            /\ Looked
            /\ Release(i)
            /\ UNCHANGED stage
       ELSE /\ pc' = [pc EXCEPT ![i] = "download"]
            /\ stage' = [j \in Installers |->
                           IF j = i THEN "partial"
                           ELSE IF pc[j] = "dead" /\ "NoSweep" \notin Faults THEN "none"
                           ELSE stage[j]]
            /\ UNCHANGED <<holder, verdicts>>
    /\ UNCHANGED <<dl, entry, sealed, changed, extracted, tampered>>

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
    /\ UNCHANGED <<entry, sealed, changed, tampered, verdicts>>

\* `seal`, `manifest`, `write_sealed` (manifest, then the flushed receipt) and the top
\* directory's chmod, all in the stage. "SealAfterPublish" renames first and seals the published
\* entry after, as the code did before.
Seal(i) ==
    /\ pc[i] = "seal"
    /\ IF "SealAfterPublish" \in Faults
       THEN UNCHANGED stage
       ELSE stage' = [stage EXCEPT ![i] = "sealed"]
    /\ pc' = [pc EXCEPT ![i] = "publish"]
    /\ UNCHANGED <<holder, dl, entry, sealed, changed, extracted, tampered, verdicts>>

\* `fs::rename(stage, entry)` within the entry's directory: fails onto an entry already there (a
\* non-empty directory).
Publish(i) ==
    /\ pc[i] = "publish"
    /\ IF entry = "absent"
       THEN /\ entry' = IF dl[i] = "bad" THEN "bad" ELSE "valid"
            /\ sealed' = (stage[i] = "sealed")
            /\ pc' = [pc EXCEPT ![i] = IF stage[i] = "sealed" THEN "done" ELSE "sealing"]
            /\ UNCHANGED holder
       ELSE /\ pc' = [pc EXCEPT ![i] = "failed"]
            /\ Release(i)
            /\ UNCHANGED <<entry, sealed>>
    /\ stage' = [stage EXCEPT ![i] = "none"]
    /\ UNCHANGED <<dl, changed, extracted, tampered, verdicts>>

\* Only under "SealAfterPublish": the published entry sealed, its receipt written.
SealLate(i) ==
    /\ pc[i] = "sealing"
    /\ sealed' = TRUE
    /\ pc' = [pc EXCEPT ![i] = "done"]
    /\ UNCHANGED <<holder, stage, dl, entry, changed, extracted, tampered, verdicts>>

\* An install that returned drops its lock.
Finish(i) ==
    /\ pc[i] = "done"
    /\ holder = i
    /\ Release(i)
    /\ UNCHANGED <<pc, stage, dl, entry, sealed, changed, extracted, tampered, verdicts>>

\* A kill: the kernel releases its flock; its stage stays where it was.
Crash(i) ==
    /\ pc[i] \in Live
    /\ pc' = [pc EXCEPT ![i] = "dead"]
    /\ Release(i)
    /\ UNCHANGED <<stage, dl, entry, sealed, changed, extracted, tampered, verdicts>>

\* The user who owns the store makes the entry writable, changes a file, and seals it again or
\* leaves it writable.
Tamper ==
    /\ ~tampered
    /\ entry # "absent"
    /\ \E resealed \in BOOLEAN : sealed' = (sealed /\ resealed)
    /\ changed' = TRUE
    /\ tampered' = TRUE
    /\ UNCHANGED <<pc, holder, stage, dl, entry, extracted, verdicts>>

\* `Store::lookup` or `Store::verify` by anyone, at any time.
Read ==
    /\ entry # "absent"
    /\ Looked \/ Verified
    /\ UNCHANGED <<pc, holder, stage, dl, entry, sealed, changed, extracted, tampered>>

\* Every install has returned, failed or died and no lock is held: the behavior may stop here.
\* Anything else that cannot move is a deadlock TLC reports.
Terminated ==
    /\ \A i \in Installers : pc[i] \in {"done", "failed", "dead"}
    /\ holder = 0
    /\ UNCHANGED vars

Next ==
    \/ \E i \in Installers: Check(i) \/ Lock(i) \/ Recheck(i) \/ Download(i) \/ Seal(i)
                             \/ Publish(i) \/ SealLate(i) \/ Finish(i) \/ Crash(i)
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

\* Installs that did not die unpack at most once between them: the others wait on the lock and
\* find the entry.
LiveInstallsExtractOnce == Cardinality({i \in extracted : pc[i] # "dead"}) <= 1

\* Nothing that failed its size or digest check is ever published.
OnlyVerifiedDownloadsPublished == entry # "bad"

\* Whatever is published is whole and sealed from the moment it appears: until someone changes
\* it, an entry at its path is sealed.
NoPartialEntryPublished == (entry # "absent" /\ ~changed) => sealed

\* No lookup or verify hands out an entry that is not sealed (partial, or made writable).
NoUnsealedEntryReturned == ~returnedUnsealed

\* No verify hands out an entry whose content differs from its manifest.
VerifiedEntriesAreUnchanged == ~verifiedChanged

\* While an install builds, under the lock, nothing a dead install staged is left.
DeadStagingSweptBeforeBuild ==
    \A i, j \in Installers : (i # j /\ pc[i] \in Building) => stage[j] = "none"

\* Witnesses (each config expects these violated, so the baseline is not vacuous): every install
\* returns the one entry; an install killed after unpacking is followed by one that succeeds; a
\* lookup hands out an entry its owner edited and sealed again (lookup's documented limit).
NotAllShareTheEntry == ~(\A i \in Installers : pc[i] = "done")
NoRecoveryAfterKill == ~(\E i, j \in Installers : pc[i] = "dead" /\ i \in extracted /\ pc[j] = "done" /\ j \in extracted)
LookupMissesResealedEdit == ~lookupReturnedChanged
====
