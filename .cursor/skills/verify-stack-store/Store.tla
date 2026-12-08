---- MODULE Store ----
\* One store entry (one key) and the installs racing to create and use it: src/runtime/store.rs.
EXTENDS Naturals, FiniteSets
CONSTANTS Installers, Faults

ASSUME Faults \subseteq {"SkipHash", "NoLock", "NoRecheck", "ReleaseBeforeSeal", "NoSweep",
                         "LookupIgnoresSeal", "LookupIgnoresLock", "VerifyTrustsReceipt"}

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
    killedSealing,          \* an install was killed between its rename and its seal
    refusedHealthy          \* some look refused an entry that is whole, unchanged and was not left by a kill

vars == <<pc, holder, stage, dl, entry, sealed, changed, extracted, tampered,
          returnedUnsealed, verifiedChanged, lookupReturnedChanged, killedSealing, refusedHealthy>>
verdicts == <<returnedUnsealed, verifiedChanged, lookupReturnedChanged, refusedHealthy>>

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

\* `Store::lookup`: a real directory sealed 0555, with a read-only regular receipt naming this key
\* and identity. Walks nothing, so an edit resealed by the owner passes. "LookupIgnoresSeal"
\* accepts whatever directory is there.
LookupAccepts == entry # "absent" /\ (sealed \/ "LookupIgnoresSeal" \in Faults)

\* `Store::verify`: lookup, then the tree against the manifest. A tree unpacked from a bad
\* download has its own manifest, so only the install's check of the download keeps it out.
\* "VerifyTrustsReceipt" stops at lookup.
VerifyAccepts == LookupAccepts /\ (~changed \/ "VerifyTrustsReceipt" \in Faults)

\* `probe_lock` in `look`, for a reader without the lock: an unsealed entry whose lock an install
\* holds is between that install's rename and its seal, so not there yet. "LookupIgnoresLock"
\* refuses it like any other unsealed entry.
Publishing == entry # "absent" /\ ~sealed /\ holder # 0 /\ "LookupIgnoresLock" \notin Faults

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
    /\ UNCHANGED <<holder, stage, dl, entry, sealed, changed, extracted, tampered, killedSealing>>

\* `lock.lock_exclusive()` on <tool>/<version>/.lock-<entry>. "NoLock" takes nothing.
Lock(i) ==
    /\ pc[i] = "wantlock"
    /\ IF "NoLock" \in Faults THEN UNCHANGED holder ELSE holder = 0 /\ holder' = i
    /\ pc' = [pc EXCEPT ![i] = "recheck"]
    /\ UNCHANGED <<stage, dl, entry, sealed, changed, extracted, tampered, verdicts, killedSealing>>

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
    /\ UNCHANGED <<dl, entry, sealed, changed, extracted, tampered, killedSealing>>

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
    /\ UNCHANGED <<entry, sealed, changed, tampered, verdicts, killedSealing>>

\* `seal`, `manifest` and `write_sealed` (manifest, then the flushed receipt), all in the stage;
\* its top directory stays writable for the rename (macOS before 26 asks for write access to a
\* directory renamed even within its parent).
Seal(i) ==
    /\ pc[i] = "seal"
    /\ stage' = [stage EXCEPT ![i] = "sealed"]
    /\ pc' = [pc EXCEPT ![i] = "publish"]
    /\ UNCHANGED <<holder, dl, entry, sealed, changed, extracted, tampered, verdicts, killedSealing>>

\* `fs::rename(stage, entry)` within the entry's directory: fails onto an entry already there (a
\* non-empty directory). The entry is at its name, its top directory not sealed yet, the lock
\* still held. "ReleaseBeforeSeal" drops the lock here.
Publish(i) ==
    /\ pc[i] = "publish"
    /\ IF entry = "absent"
       THEN /\ entry' = IF dl[i] = "bad" THEN "bad" ELSE "valid"
            /\ sealed' = FALSE
            /\ pc' = [pc EXCEPT ![i] = "sealing"]
            /\ IF "ReleaseBeforeSeal" \in Faults THEN Release(i) ELSE UNCHANGED holder
       ELSE /\ pc' = [pc EXCEPT ![i] = "failed"]
            /\ Release(i)
            /\ UNCHANGED <<entry, sealed>>
    /\ stage' = [stage EXCEPT ![i] = "none"]
    /\ UNCHANGED <<dl, changed, extracted, tampered, verdicts, killedSealing>>

\* The entry's top directory chmod-ed `0o555` and flushed, under the lock.
SealTop(i) ==
    /\ pc[i] = "sealing"
    /\ sealed' = TRUE
    /\ pc' = [pc EXCEPT ![i] = "done"]
    /\ UNCHANGED <<holder, stage, dl, entry, changed, extracted, tampered, verdicts, killedSealing>>

\* An install that returned drops its lock.
Finish(i) ==
    /\ pc[i] = "done"
    /\ holder = i
    /\ Release(i)
    /\ UNCHANGED <<pc, stage, dl, entry, sealed, changed, extracted, tampered, verdicts, killedSealing>>

\* A kill: the kernel releases its flock; its stage stays where it was, and an entry it renamed
\* but did not seal stays unsealed (refused from then on).
Crash(i) ==
    /\ pc[i] \in Live
    /\ pc' = [pc EXCEPT ![i] = "dead"]
    /\ Release(i)
    /\ killedSealing' = (killedSealing \/ pc[i] = "sealing")
    /\ UNCHANGED <<stage, dl, entry, sealed, changed, extracted, tampered, verdicts>>

\* The user who owns the store makes the entry writable, changes a file, and seals it again or
\* leaves it writable.
Tamper ==
    /\ ~tampered
    /\ entry # "absent"
    /\ \E resealed \in BOOLEAN : sealed' = (sealed /\ resealed)
    /\ changed' = TRUE
    /\ tampered' = TRUE
    /\ UNCHANGED <<pc, holder, stage, dl, entry, extracted, verdicts, killedSealing>>

\* `Store::lookup` or `Store::verify` by anyone, at any time.
Read ==
    /\ entry # "absent"
    /\ Looked(FALSE) \/ Verified
    /\ UNCHANGED <<pc, holder, stage, dl, entry, sealed, changed, extracted, tampered, killedSealing>>

\* Every install has returned, failed or died and no lock is held: the behavior may stop here.
\* Anything else that cannot move is a deadlock TLC reports.
Terminated ==
    /\ \A i \in Installers : pc[i] \in {"done", "failed", "dead"}
    /\ holder = 0
    /\ UNCHANGED vars

Next ==
    \/ \E i \in Installers: Check(i) \/ Lock(i) \/ Recheck(i) \/ Download(i) \/ Seal(i)
                             \/ Publish(i) \/ SealTop(i) \/ Finish(i) \/ Crash(i)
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

\* Whatever is published is whole, and sealed by the install that holds its lock before anyone
\* else can take that lock: until someone changes it, an entry at its path that is not sealed is
\* being sealed by its install, under the lock, or was left by one killed before the seal.
NoPartialEntryPublished ==
    (entry # "absent" /\ ~changed /\ ~sealed) =>
        (killedSealing \/ \E i \in Installers : pc[i] = "sealing" /\ holder = i)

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

\* Witnesses (each config expects these violated, so the baseline is not vacuous): every install
\* returns the one entry; an install killed after unpacking is followed by one that succeeds; a
\* lookup hands out an entry its owner edited and sealed again (lookup's documented limit).
NotAllShareTheEntry == ~(\A i \in Installers : pc[i] = "done")
NoRecoveryAfterKill == ~(\E i, j \in Installers : pc[i] = "dead" /\ i \in extracted /\ pc[j] = "done" /\ j \in extracted)
LookupMissesResealedEdit == ~lookupReturnedChanged
====
