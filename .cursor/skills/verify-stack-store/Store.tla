---- MODULE Store ----
\* One store entry (one key) and the installs racing to create and use it: src/runtime/store.rs.
EXTENDS Naturals, FiniteSets
CONSTANTS Installers, Faults

ASSUME Faults \subseteq {"SkipHash", "TrustReceipt", "NoLock", "NoRecheck", "PublishBeforeReceipt", "NoSweep"}

VARIABLES
    pc,          \* each install's step
    holder,      \* who holds the entry's flock (0: no one)
    stage,       \* each install's staging directory: "none", "partial" (downloading, unpacking), "complete" (sealed, receipt written)
    dl,          \* what each install downloaded: "none", "good", "bad" (fails the size or digest in stack.lock)
    entry,       \* the entry directory: "absent", "valid", "bad" (unpacked from a bad download), "tampered"
    receipt,     \* the entry holds its receipt
    extracted,   \* installs that unpacked an artifact
    tampered,    \* the entry was changed after install (at most once)
    usedTampered,  \* some lookup handed out a tampered entry
    falseRefusal   \* some lookup refused an entry no one changed

vars == <<pc, holder, stage, dl, entry, receipt, extracted, tampered, usedTampered, falseRefusal>>

Live == {"check", "wantlock", "recheck", "download", "seal", "publish", "receipt"}
Building == {"seal", "publish", "receipt"}

Init ==
    /\ pc = [i \in Installers |-> "check"]
    /\ holder = 0
    /\ stage = [i \in Installers |-> "none"]
    /\ dl = [i \in Installers |-> "none"]
    /\ entry = "absent"
    /\ receipt = FALSE
    /\ extracted = {}
    /\ tampered = FALSE
    /\ usedTampered = FALSE
    /\ falseRefusal = FALSE

\* `Store::check`: the receipt must be there and name the key, and the tree digest must be the
\* one it records. A tree unpacked from a bad download has its own digest recorded, so only the
\* install's check of the download keeps it out. "TrustReceipt" skips the tree digest.
Accepts == /\ entry \in {"valid", "bad"} \/ (entry = "tampered" /\ "TrustReceipt" \in Faults)
           /\ receipt

\* A lookup's verdict, recorded: an accepted tampered entry, or a refused entry no one changed.
Looked ==
    /\ usedTampered' = (usedTampered \/ (Accepts /\ entry = "tampered"))
    /\ falseRefusal' = (falseRefusal \/ (~Accepts /\ entry \in {"valid", "bad"}))

Release(i) == holder' = IF holder = i THEN 0 ELSE holder

\* `Store::install`'s first `check`, without the lock.
Check(i) ==
    /\ pc[i] = "check"
    /\ pc' = [pc EXCEPT ![i] = IF Accepts THEN "done" ELSE IF entry = "absent" THEN "wantlock" ELSE "failed"]
    /\ Looked
    /\ UNCHANGED <<holder, stage, dl, entry, receipt, extracted, tampered>>

\* `lock.lock_exclusive()` on locks/<...>.lock. "NoLock" takes nothing.
Lock(i) ==
    /\ pc[i] = "wantlock"
    /\ IF "NoLock" \in Faults THEN UNCHANGED holder ELSE holder = 0 /\ holder' = i
    /\ pc' = [pc EXCEPT ![i] = "recheck"]
    /\ UNCHANGED <<stage, dl, entry, receipt, extracted, tampered, usedTampered, falseRefusal>>

\* The `check` under the lock; then `sweep_staging` and `Staging::new`. "NoRecheck" goes
\* straight to building; "NoSweep" leaves what dead installs staged.
Recheck(i) ==
    /\ pc[i] = "recheck"
    /\ IF "NoRecheck" \notin Faults /\ entry # "absent"
       THEN /\ pc' = [pc EXCEPT ![i] = IF Accepts THEN "done" ELSE "failed"]
            /\ Looked
            /\ Release(i)
            /\ UNCHANGED stage
       ELSE /\ pc' = [pc EXCEPT ![i] = "download"]
            /\ stage' = [j \in Installers |->
                           IF j = i THEN "partial"
                           ELSE IF pc[j] = "dead" /\ "NoSweep" \notin Faults THEN "none"
                           ELSE stage[j]]
            /\ UNCHANGED <<holder, usedTampered, falseRefusal>>
    /\ UNCHANGED <<dl, entry, receipt, extracted, tampered>>

\* `fetch::download` checks the size and digest before `Extractor::add` unpacks a byte; a bad
\* download fails the install and its staging is removed. "SkipHash" unpacks it anyway.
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
    /\ UNCHANGED <<entry, receipt, tampered, usedTampered, falseRefusal>>

\* `seal`, `tree_digest` and `write_receipt` in staging. "PublishBeforeReceipt" renames first and
\* writes the receipt into the published entry after.
Seal(i) ==
    /\ pc[i] = "seal"
    /\ IF "PublishBeforeReceipt" \in Faults
       THEN UNCHANGED stage
       ELSE stage' = [stage EXCEPT ![i] = "complete"]
    /\ pc' = [pc EXCEPT ![i] = "publish"]
    /\ UNCHANGED <<holder, dl, entry, receipt, extracted, tampered, usedTampered, falseRefusal>>

\* `fs::rename(tree, entry)`: fails onto an entry already there (a non-empty directory).
Publish(i) ==
    /\ pc[i] = "publish"
    /\ IF entry = "absent"
       THEN /\ entry' = IF dl[i] = "bad" THEN "bad" ELSE "valid"
            /\ receipt' = (stage[i] = "complete")
            /\ pc' = [pc EXCEPT ![i] = IF stage[i] = "complete" THEN "done" ELSE "receipt"]
            /\ UNCHANGED holder
       ELSE /\ pc' = [pc EXCEPT ![i] = "failed"]
            /\ Release(i)
            /\ UNCHANGED <<entry, receipt>>
    /\ stage' = [stage EXCEPT ![i] = "none"]
    /\ UNCHANGED <<dl, extracted, tampered, usedTampered, falseRefusal>>

\* Only under "PublishBeforeReceipt": the receipt written into the published entry.
WriteReceipt(i) ==
    /\ pc[i] = "receipt"
    /\ receipt' = TRUE
    /\ pc' = [pc EXCEPT ![i] = "done"]
    /\ UNCHANGED <<holder, stage, dl, entry, extracted, tampered, usedTampered, falseRefusal>>

\* An install that returned drops its lock.
Finish(i) ==
    /\ pc[i] = "done"
    /\ holder = i
    /\ Release(i)
    /\ UNCHANGED <<pc, stage, dl, entry, receipt, extracted, tampered, usedTampered, falseRefusal>>

\* A kill: the kernel releases its flock; its staging stays where it was.
Crash(i) ==
    /\ pc[i] \in Live
    /\ pc' = [pc EXCEPT ![i] = "dead"]
    /\ Release(i)
    /\ UNCHANGED <<stage, dl, entry, receipt, extracted, tampered, usedTampered, falseRefusal>>

\* Someone changes a file in the installed entry.
Tamper ==
    /\ ~tampered
    /\ entry \in {"valid", "bad"}
    /\ entry' = "tampered"
    /\ tampered' = TRUE
    /\ UNCHANGED <<pc, holder, stage, dl, receipt, extracted, usedTampered, falseRefusal>>

\* `Store::lookup` by anyone, at any time.
Read ==
    /\ entry # "absent"
    /\ Looked
    /\ UNCHANGED <<pc, holder, stage, dl, entry, receipt, extracted, tampered>>

\* Every install has returned, failed or died and no lock is held: the behavior may stop here.
\* Anything else that cannot move is a deadlock TLC reports.
Terminated ==
    /\ \A i \in Installers : pc[i] \in {"done", "failed", "dead"}
    /\ holder = 0
    /\ UNCHANGED vars

Next ==
    \/ \E i \in Installers: Check(i) \/ Lock(i) \/ Recheck(i) \/ Download(i) \/ Seal(i)
                             \/ Publish(i) \/ WriteReceipt(i) \/ Finish(i) \/ Crash(i)
    \/ Tamper
    \/ Read
    \/ Terminated

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ pc \in [Installers -> Live \cup {"done", "failed", "dead"}]
    /\ holder \in Installers \cup {0}
    /\ stage \in [Installers -> {"none", "partial", "complete"}]
    /\ entry \in {"absent", "valid", "bad", "tampered"}

\* Installs that did not die unpack at most once between them: the others wait on the lock and
\* find the entry.
LiveInstallsExtractOnce == Cardinality({i \in extracted : pc[i] # "dead"}) <= 1

\* Nothing that failed its size or digest check is ever published.
OnlyVerifiedDownloadsPublished == entry # "bad"

\* A changed entry is never handed out.
NothingTamperedIsUsed == ~usedTampered

\* A reader never sees a partial entry: anything at the entry's path is whole, so no lookup
\* refuses an entry no one changed.
NoPartialEntryObserved == ~falseRefusal

\* While an install builds, under the lock, nothing a dead install staged is left.
DeadStagingSweptBeforeBuild ==
    \A i, j \in Installers : (i # j /\ pc[i] \in Building) => stage[j] = "none"
\* Witnesses (each config expects these violated, so the baseline is not vacuous): every install
\* returns the one entry; an install killed after unpacking is followed by one that succeeds.
NotAllShareTheEntry == ~(\A i \in Installers : pc[i] = "done")
NoRecoveryAfterKill == ~(\E i, j \in Installers : pc[i] = "dead" /\ i \in extracted /\ pc[j] = "done" /\ j \in extracted)
====
