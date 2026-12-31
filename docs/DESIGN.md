# Design

What the parts of Stack promise each other. A change here is a change of version, not a detail.

## Names

- A **record** is named by the SHA-256 of its canonical JSON: UTF-8, keys in byte order, no spaces, and no number but
  64-bit signed integers. A decimal is its text (`"0.7"`); a bare decimal in a file someone wrote becomes the shortest text
  of the same 64-bit number.
- An **artifact** is a file or a directory tree. Its name is the name of the record `{"v":1,"files":[…]}` with
  `path`, `sha256`, `size` and `exec` of each file, in byte order of the path. Links to files are followed; links to directories
  inside the tree and names that are not UTF-8 are refused.
- An artifact can have an **origin**: `hf://ORG/REPO@COMMIT`, a public repository of the Hugging Face Hub at one commit, or one file or directory (`…/DIR/`) of it. It has the name that these files would
  get from a directory, and none can be executed. The origin is not part of the name.
- An **item** of an exam is named by its input alone, as chat messages. Two that ask the same are one item, whatever pool
  they come from.
- A setting has a **path**, such as `engine.options.ctx`. A dot inside a name is written `\.`.
- Rates are in parts per million (`_ppm`), chances and allowances in parts per billion (`_ppb`), money in millionths of a
  dollar (`usd_micro`), times in microseconds (`_us`) unless the name says otherwise.

`tests/vectors/core.json` holds examples of every rule here and of the keep rule. Rust and a second implementation in
Python (`adapters/tests/reference.py`) both reproduce it.

## Histories

State is what an append-only list of events adds up to. There are two lists, because two parties write them:
**work** (`src/work.rs`: runs, launches, money) and **judge** (`src/judge.rs`: exams, policies, allowances, verdicts, Lines).

- A command decides on the current state and appends its events as one transaction. No other writer comes between the
  two, so nothing is ever decided on an old state.
- A transaction is on disk before the command answers. A writer that dies at any byte leaves either all of it or nothing.
  The end of its line is written once the rest is on disk. Whoever finds a whole line without its end brings it to the disk
  before answering from it, so nobody acts on what a power cut could still undo.
- What a reader could not take in again, such as JSON nested too deep, is refused before it is written.
- On one machine a history is a file with one transaction per line, under a file lock. A server keeps the same transactions
  in a table whose sequence number is unique.

### Runs

| Rule | |
|---|---|
| Accepted before any effect | A run's experiment, key and highest cost, the origins of its artifacts and the runs that it named, are written first |
| Same request, same run | The key is the caller's; the same key with another experiment is refused. Without a key, the same experiment is the same run until that run fails or is stopped |
| Armed before sent | A launch may exist from the moment it is written as armed. Its key at the backend is `<home>-<run>-<launch>` and is never used again |
| No second launch | When an answer is lost, the backend is asked to find the key. Nothing is started again on a guess |
| Closed last | A run ends only after every launch of it has ended for certain |
| No dead engine | A measurement has failed if the engine's program did not say once more what it is after the last answer, or was started again. An end after that, as by a time limit, harms nothing. It keeps what it measured. The same request without a key is then another run |
| Files stay what they are | After a measurement or a job the files here that it named are hashed again. One that is not what its name says is a doubt in the result, and so is one that was replaced since the run first used it: `runs/<run>-copies` keeps the inode and the birth of each copy for that, also for the next driver. An exam does the same. The times of a file would be quicker to look at, but do not suffice: on APFS a write to mapped memory showed in none of them until it was synced |
| Money | A run is accepted only if what ended runs cost, plus the highest cost of every open run, stays within the grant. It never costs more than it was accepted with: a launch that does not fit into what is left of that is refused, also if the grant would cover it. The grant is looked at again when a launch is armed, and before it is sent if it may not exist yet, because it may have been lowered or have expired. The last part of a grant can be kept for exams; for every other run the grant is smaller by that part. Until a launch has ended it counts at the highest price it was ever armed at. What it cost is what the backend says once it is `ended` or `lost`, and nothing it said before |

A **driver** process carries each run forward and holds its lock. It keeps nothing to itself: when it dies, the next
`stack` command by anyone starts another, which reads the history and goes on from there. Scorers, generators and other short
programs that a driver runs carry `STACK_DRIVER=<home>-<run>`: the next driver ends what a dead one left of them, and so does `stack stop`,
except what hides its environment. Each has an end of its own at its time limit.

### Files from the Hub

`adapters/hub.py` asks the Hub, without a login. Only it does.

| | |
|---|---|
| `stack put` | It asks for the commit, which must be one and not a name for another, and for the list of its files. The Hub has the SHA-256 of large ones. Small ones are read and hashed, and not stored. The record and the origin are written, and the files are not here. A later origin of the same artifact takes the place of the one before. If its files are here and changed, `put` is refused |
| A run is accepted | It remembers the origins that its artifacts have at that moment. Only these it gets from the Hub at its price, whatever is put later. If the best version of a Line has changed since, the files of the new one are taken as the backend has them, or go there from here. `stack why` tells the origins. For a Line it tells those of the run that made the best version, and for version 0 those of the store |
| Something here needs the files | They are brought to a new directory, and that becomes the artifact only if it has its name. A download that breaks off goes on from there |
| A new launch needs them, at a backend with a `hub` | If the run was accepted with an origin and the backend does not `hold` the artifact, a launch of its own brings it: the same program, on a machine without a GPU, with a `network` of `huggingface.co`, `*.huggingface.co` and `*.hf.co`. It reads the list again, compares the SHA-256 of all files with the name, and ends with 0 only if they are right. Then `keep` gives its output the name. It is done before the launch that needs it, which gets no network by this. What a job of the run made, such as a checkpoint, goes there from here, also if the Hub has the same files |
| It is refused or fails, `keep` is refused, or the backend loses the files later | If the files are here too, they go to the backend from here. If not, the run fails with what the program said, or with `files_lost`. A run brings an artifact once at most |
| Money | That launch counts like any other. The run is accepted with its highest price for each such artifact, whether or not the backend has it. It may take 600 seconds and one more for each 20 MB |
| The exam | Files that were not here when its first round began, at a backend with a `hub`, are not hashed again after it: those at the backend were mounted read-only. All others are, and a directory that has vanished counts against the version. A driver that comes back to an exam before it is open ends its engines, and goes on with what brings files |
| Refused | A branch or tag, a commit that is not there, a private or gated repository, no connection. All have the code `refused` and a reason. Stack does not look at what the files are, as with any `put`: whether an engine takes them is for its adapter |

### Exams

1. The Line's next exam is planned: its level, and how many items show the policy's effect at least four times in five at that level.
   Its items are drawn, to know that there are enough. That shows them to nobody.
2. The candidate and the best version are each started once, asked one thing that is no item, and checked. What fails
   until here costs no allowance and no items. So does a candidate that differs from the best version in nothing, or in a path the
   policy does not free. What a backend asks for the time is paid all the same. If both run `together`, the candidate is started first, because its files may
   not be there yet, and the best version would run and be paid while they are brought.
3. The items are drawn again, without those that somebody has measured since. Then **the exam is opened**: the family is charged,
   and the items are used up. Only then is anything shown.
4. Each round shows both versions the same items, one version after the other. A coin of the exam's seed says which goes first.
   Each has a new process in each round after the first. In the first round it has the one that was checked, if that could stay: both can if
   the backend says that it runs two engines `together`, as Modal does. If not, the version that goes first is checked last and stays, and the other is started again.
   Whenever an engine is started, it is asked the thing that is no item and checked before it sees an item. So both versions have done the same before
   their questions, whoever goes first. An engine that stayed and has ended since loses its questions: it is not started again.
   It also waits, while the items are drawn or the other version is asked. So if it reaches `max_seconds` before it is done, the exam is void, whichever version it is.
   The run is accepted with the price of all these starts, and of one more of the dearer version: two for each round and one if both run `together`, or else two.
   If more are lost than that pays for, the next start is refused with `reservation_spent`. Before the exam was opened the run then fails, and after it the exam is void.
5. **The verdict is recorded** with the evidence it follows from. A pass moves the Line in the same transaction. If the engine of a version tells its calls, or its record has
   `engine.outside`, the result of the run also has what the version has `used` in the whole exam: `tokens`, and `calls` or `outside` where the engine tells them. The first two are sums, never of a single item or round. They are
   recorded with the verdict and told beside it, and add no rule to it. An exam that broke off has none.

- Only one exam of a family is open at a time. An item is used once, across all Lines, policies and exams, and not at all if a measurement
  of the project has asked it.
- What a generator or scorer says when it fails is kept in `judge/<run>.log` and not told to the agent: it may hold items.
- An exam that breaks off, or that its run leaves open for any reason, is void. It stays charged and its items stay used, because someone may have seen them.
- A Line has a revision. If it moved or got new rules while an exam was open, the verdict stands but moves nothing and earns
  nothing.
- A best version that misses its own record in two exams in a row gives way to the version it beat, and its family loses
  what it earned, once: if the owner makes it the best again and it gives way again, that costs nothing more. The anchor cannot give way; its record is dropped and measured anew.

### Audits

Each keep can be wrong with a small chance, and each can cost a little of what is not the goal. An audit measures what all keeps of a Line are worth together: it is an exam
of its best version, in the place of the candidate, against the anchor, in the place of the best version.

- It accepts nothing, so its level is 0, and by that it is known in the history and in its evidence. The family is charged nothing and earns nothing. Its size is that of the
  family's first exam. In all else it is opened, shown, paid, recorded and void like any other.
- A fail makes the best version give way as if it had missed its own record twice. A pass changes no version.
- The judge records the number of the audited version, and whether the verdict counted: it does not if it is void, or if the Line moved or got new rules meanwhile.
  `stack audit` with the key of an audit of the Line finds that one, whatever the best version is now.
- A version has one audit. Only after a void one, or one during which the Line moved or got new rules, there can be another.
- With `audit_every` in the policy, no candidate has its exam once that many versions were kept since an audit last passed, unless the best version has had its audit. The anchor needs none.
- An anchor that misses its own record makes the audit void. That record is dropped at once, because no exam would replace it.

## The keep rule

`verdict(evidence)` in `src/verdict.rs` is a pure function in integers. The first line that applies decides.

| | Outcome |
|---|---|
| The exam broke off | void, `broken_off`, with what happened in `fault` |
| The best version was not verified | void, `best_unverified` |
| The best version misses its own record | void, `best_drifted` |
| The candidate was not verified | fail, `unverified`. In an audit void, because there it is the best version |
| The two differ in something the policy does not free | fail, `not_comparable`. In an audit void, and only if the goal is speed and they differ in `place` or `load` |
| A floor is not shown | fail, `below_floor` |
| The gain is not shown | fail, `no_gain_shown` |
| Otherwise | pass, `gain_shown` |

- **Good** means correct, whole and in time. An item that was drawn and has no answer is not good.
- **Quality**: of the items on which the two disagree, the chance that the candidate wins at least this many if each is a
  coin toss. **Speed**: the same over rounds; a round is won if the candidate is better by the policy's effect. A request that
  never got its whole answer took forever, and the time spent on it counts.
- **Floor**: the chance that a version at exactly the floor gets at least this many good answers.
- **Audit**, which is an exam at level 0: a floor is not shown if the share of good answers is below it, and the gain is not shown if the goal's metric is not better than the
  anchor's, for speed in the middle round. No chance is asked for: every version between the two has passed an exam. The recipes may differ in what the policy does not free, because the rules may have changed since the anchor.
- Each chance must be at most the exam's **level**. With allowance `w` and bet `b` the level is `b·w/(1+w)`, and the
  charge is `level/(1−level)`. A family starts with `α(1−α)`. A pass that moves its main Line gives back the charge and `α`;
  any other pass gives back nothing. So of the versions that bring nothing, a family keeps on average at most `α` times
  (passes + 1).
- That holds as far as each exam is a fair sample: items are drawn at random from what the pool holds or the generator can
  make and no exam or measurement has shown, however the answers to those were; and which version goes first in a round is a coin toss, so that anything that comes and goes hits both
  alike. It says nothing about questions the pool does not hold, or about another place.
- An exam is as large as it must be for a candidate that wins everything to pass, and shows at most 20,000 items. A policy that
  would need more is refused.
- **Record**: the best version misses it if its share of good answers differs by more than `z` standard errors, or, when
  the goal is speed, if its median round differs by more than a share and every round is slower, or every round faster, than all of the record.
  A record of another metric or made under other conditions says nothing and is replaced.
- **How long it lasts**: `exams_without_a_pass`, in the answers to `stack seal` and `--plan`, follows from the same functions: level, charge and size of one exam after the other, until the allowance
  is spent, there are 1000, or, for a file, its unused items are too few. An audit that is due comes first and takes its items too, unless it has begun and has them. It is a forecast that no verdict depends on. A measurement in between can take items as well.

### What must be equal

Every version has a record of what was observed while it ran, by path: `subject.*` (weights, adapter, system prompt),
`engine.*` (adapter, build, options), `sampling.*`, `exam.*`, `place.*` (backend, device, gpus, system) and `load.*`. Two versions
compare on speed if all of it is equal, and on quality if all but `place` and `load` is. The policy's `free` paths are left out;
`exam`, `place` and `load` can never be free. What an engine reports about its weights is under `subject.weights.`, because it
changes when they do. It is free too if the whole `engine` is, because another engine may load the same files in another way.
An adapter whose engine asks a model somewhere else names that in `identity` as `engine.outside`. That is the word of the adapter, and nothing checks it. The adapter is the owner's as long as the policy does not free
`engine` or `engine.adapter`. If it does, `outside` proves nothing, and neither does its absence. It is part of what must be equal, like everything under `engine`.

A version is **verified** if what the engine reports includes all that its plan expects, is the same before and after, cannot be
changed by a request, the backend started one program for it and shows that this did not start again, and its files have the
same digest afterwards. A plan that does not mount every artifact of the recipe, or does not expect every engine option as the
recipe has it, is refused before anything starts.

## Adapters

An adapter is a program: one JSON object on stdin, one on stdout, anything on stderr.

```
{"v":1,"op":"plan","in":{…}}   →   {"ok":…}   or   {"refuse":{"code":…,"why":…,"field":…,"needs":…}}
```

`code` is `unsupported`, `unknown_option`, `wrong_format` (with `needs`), `too_big`, `over_limit`, `no_capacity` or `conflict`. A refusal exits with 0;
any other exit and any answer of another shape, such as an array in the place of an object, another `code` or another field in a refusal, is a failure of the adapter. An adapter never rounds, substitutes or falls back.
The shapes are the types in `src/adapter.rs`. A field that Stack does not know in an answer is an error, and so is one that an
engine does not know in a recipe or a place, because it would run something else than was asked.

**Backend**: starts programs somewhere.

| op | in | ok |
|---|---|---|
| `describe` | `{}` | `Site` |
| `quote` | `{launch, place}` | the most it can cost, in `usd_micro` |
| `submit` | `Order` | a handle. The same order again gives the same handle; another order under its key is refused with `conflict` |
| `find` | `{key}` | the handles of the key, ended ones too. An empty list promises that nothing started and nothing will |
| `observe` | `{handle}` | `Seen`. Of a launch that has ended, `seconds` says how long it ran, or the time that it is charged for if that is longer. It can be left out |
| `stop` | `{handle}` | `null`, once nothing of the launch runs. A failure if that is not certain |
| `logs` | `{handle, bytes}` | the last bytes it printed, as text |
| `fetch` | `{handle, into}` | `null`, once a new directory `into` holds what the program wrote to `{out}` |
| `keep` | `{handle, artifact, files}` | `null`. This launch had ended, and what `fetch` gave from it after that, or what it brought from the Hub, is the artifact, with `path`, `sha256`, `size` and `exec` of each file. The backend may mount it from where it is, if it still has these files. The answer promises that the backend `holds` it now. After a failure the next launch that needs the artifact brings it from here, if the files are here |
| `holds` | `{artifact}` | whether a launch can mount the artifact without its files from here. Only a backend whose `Site` has `hub` is asked, which says that `network` reaches the Hub and that `keep` works |

In `argv` and `env` of a launch the backend fills in `{mount:NAME}`, the directory of an artifact; `{port:NAME}`; `{host}`, the address
to listen on so that the port is reached; and `{out}`.

The backend ends a program `place.max_seconds` after it started, even if nobody is left to watch. Waiting for a free device does
not count. Mounts are read-only where the backend can enforce it.

If `Site` says `idle`, the backend also ends an engine that serves once it had no request for `place.idle_seconds`, or for `place.yield_seconds` while another launch waits for its
GPU. The reason is then `idle`, and each request before was answered to its end. An experiment with these fields is refused if `Site` does not say `idle`, or if it is no `serve`, and
so is a policy. Without them, `idle` is no good end, and neither is it before the run has noted that the engine is ready and what was asked for: then the
run has failed, with what the check of the engine said, or because the time was over too early. The driver looks once more before it notes that, so it notes no engine that has ended. If the backend started the program again after the check,
and that one ended as `idle`, the run has failed too, and the end of the launch says so. Either way it starts no other engine. The adapter of the engine is told neither of
these fields nor of `idle` in `Site`.

While a program runs, `reason` in `Seen` says why the backend is ending it. `stack status` tells the weights of an engine under `active` only without that, and only while `generation`
is that of the program which was checked. A backend that gives no `generation` has no `active`.

On this machine the holder of the program then stands in front of the engine, which has a port of its own: `urls.http` is where the holder listens. It passes on every byte in both
directions and reads none, so `probe` and `identity` still ask the engine. A request is a connection, from when the holder takes it until the engine has said all or the connection of the client breaks.
A client that has only said all still gets its answer. The holder takes
connections and ends the engine under one lock: it either passes a request on and lets it be answered, or turns it away. Without these fields the engine is reached directly.
Who waits for the GPU has a lock on `~/.cache/stack-gpu-wanted`, which ends with the process that waits. One that cannot have it waits all the same, but no engine gives way to it.

**A job** is one launch with the program of the experiment and the image of `place`. A run may start it `job.starts` times. When a launch has ended without an exit code, the driver fetches
its files and looks for the highest step above the last one in `{out}/ckpt` whose `DONE` lists all other files with their hashes. It stores that checkpoint and ends the launch. What
the launch cost, the name of the checkpoint, its step, the number of starts and the seconds left are written down as one transaction, and only then the next launch starts and mounts the checkpoint. The step is in the
name of that launch, so each checkpoint is gone on from once, whichever driver does it. If that was the last start that the run may have, the checkpoint is stored and the reason of the run names it. Nothing else is
written down, so another driver finds it again. If a job with `starts` 1 is ended from outside, nothing is fetched. A launch whose handle is written down, or that was allowed more than six days ago, is never sent again,
because a backend may have forgotten its key. If it has, the launch counts with the most that it could cost.

With `job.max_seconds_in_all` the run is accepted with the price of that time and not of all starts: the quote for `max_seconds` as often as it fits in, and the quote for the rest. A launch gets
`max_seconds`, or what is left if that is less. What is left is the time for all less the `seconds` of each launch that ended, and a launch without `seconds` counts with its whole limit. If the quote
for this limit is more than the run still holds, because a backend rounds or charges for more than time, the driver looks for the longest limit that fits, with at most 22 questions. Below a minute and a tenth of `max_seconds` the limit is 0, nothing is started,
and the run fails with `time_limit`. The limit is added to the note before the launch is armed. A driver that finds a note without it works it out again, and one that finds it sends the same order. [`arm`](#runs)
still refuses what does not fit.

**Engine**: answers requests in the form of `/v1/chat/completions`, as a stream: each event is one line `data: <JSON>`, a line
ends in LF or CRLF, and `data: [DONE]` is the last. An answer is whole if it has one choice, a finish reason of `stop`, `length` or
`tool_calls`, the count of its tokens, that end, and neither an error nor anything after it. One that ends with `length` before it has the
`max_tokens` or `max_completion_tokens` of the request is not whole: the engine cut it shorter than the recipe says. Its time runs to that end. The request
is in flight until the engine ends the response, as it is for any client that uses its connections again. If the items of a measurement have an
`at_ms`, each is due at that time and not when another has ended; it waits only if `load.concurrency` are in flight, and its times and its deadline count from when it
was due. In `sampling` the text of a
decimal is sent as the number it stands for, except in `stop`. An engine that asks a model several times for one answer says how often in `usage.calls`, beside `usage.completion_tokens`, which are then those of all
calls, as in the metric `tokens_per_ks`. The row of the answer has it as `calls`, and has no such field if the engine does not tell. Both count also if an error comes after them.

| op | in | ok |
|---|---|---|
| `plan` | `{recipe, place, site, files}`, where `files` lists path and size of each file by artifact | `Plan`. The same question gives the same bytes |
| `probe` | `{url, request}` | whether it has given a whole answer to a real request. It asks `say ready`, which no exam has as a question |
| `identity` | `{url, request}` | `Identity`, read back from the engine and not from the plan |

**Exam programs**: a scorer or a generator is an artifact with one executable file.

| op | in | ok |
|---|---|---|
| `score` | `{answers: [{input, reference, answer}]}` | `[true, false, …]`, in the same order |
| `items` | `{seed, numbers}` | one item per number, which follows from `seed` and the number alone |

The numbers asked for are `hmac(seed, "item:<counter>")`, its first eight bytes with the top bit cleared, for a counter that only
goes up. So neighbouring numbers may give items that are alike. Before an exam is sealed, each of its programs is asked once. When a
policy is sealed, the items of its next exam are drawn to see that there are enough, and used for nothing.

`adapters/tests/fakes/` holds a stand-in for the Hub, whose address the tests put into `STACK_HUB`, and a backend and an engine that keep these contracts and, when told to, break them in the ways that
Stack has to survive.

### Modal

The backend `modal` (`adapters/modal.py`) keeps on this machine only in which environment of which Modal workspace the project is. In another one nothing is known of
its launches, so there every question fails. A launch is one Sandbox. What a key stands for is an entry in a Dict, which Modal writes only if there is none: of all who try, one wins.

| Promise | How it is kept |
|---|---|
| One start per key | `submit` uploads what is needed and then tries to write the entry. Only who wrote it makes a sandbox, writes that down too, and tells it to go. A sandbox starts nothing until then, and ends after 60 s if nobody tells it |
| `find` | It tries to write that the key is given up. If that wins, no `submit` can win any more, and none has made anything |
| A sandbox that comes too late | Who made the sandbox looks at the clock and then writes it down. Whoever looks 60 s or more after the entry can only write down that the launch gets none. What was written first counts, and who made a sandbox in vain ends it. Such a launch is lost, never starts, and is charged for those 60 s |
| An answer that is lost | `submit` asks Modal once for a sandbox, under a name that no other has. If Modal does not say no, but its answer is lost or unclear, `submit` looks for a sandbox of this name, five times with pauses of 15 s in all, and goes on with it. It never asks for a second one, which would cost too. If it finds none, the launch is lost as above, and `stop` looks for the name once more |
| A `submit` that dies | Before the entry it made nothing but volumes. After it, the next `submit` or `observe` tells the sandbox to go, if it was written down |
| The files | Each upload goes to a new volume. That gets the name of the artifact only if the files here have that name afterwards and none of them was touched since before the upload, not even to be changed back. A volume with such a name is never written to |
| What a job made | A launch that names `{out}` writes there to a volume of its own. The artifact has the name of the files that came here, or that the program which brought them from the Hub has hashed. `keep` gives this name to the volume, once Modal says that the sandbox has terminated, and only if paths and sizes there are those of the files here. If there is no volume of this name in the end, `keep` is refused. So the next launch uploads nothing. A checkpoint is a part of a volume and is uploaded. What failed, was stopped or made files that Modal had already keeps the volume of its own, until someone deletes it |
| The limit | `timeout` in the sandbox, counted from the go. If it ends the program it writes that down beside the log, and only that counts as `time_limit`. The sandbox itself ends 60 s and `grace_s` later, counted by Modal from when it has a machine |
| The device | Every GPU is asked for its name, whether or not the place names one. The launch is `starting` until they have answered. The device is the one ordered only if there are as many as ordered |
| `stop` | A launch that has no sandbox yet gets none any more, whatever the clocks say. Otherwise it is done when Modal says `terminated`. An answer that does not come is a failure of the call, never an end |
| `quote` | The price of the sandbox's longest life. It cannot use more cores or memory than it asked for |
| `network`, mounts | Only the hosts of `launch.network` are reached, over TLS. Volumes are mounted read-only |

What it cannot promise:

- Modal forgets an entry that nobody read for seven days. From then on `find` says that nothing was started, and the key could be used again. No program is
  running by then. So Stack never sends a launch again whose handle it has written down, nor one that was allowed more than six days ago: that it only looks for. If it does not find it, the launch counts with its quote, as it may have run, and the run fails, unless that launch
  only had to bring files that are here too.
- What a program cost is counted from when it was first seen to run, or from `submit` if it ended before anyone looked or before its GPUs were known. If it was stopped or given up and has no exit code, it only waited for a machine and cost
  nothing: each of 22 programs that we stopped while they started had one. The cost is never above the quote. Storage, also of an upload that broke off, and traffic that is not free, are not in it.
- An image needs `sh` and a `timeout` that knows `-v`, as that of GNU does. In others, such as those of Alpine, nothing starts. If a launch names `{out}`, it also needs `find`,
  and a `sha256sum` that knows `-z`.
- For some seconds Modal can give out a file that was just written to a volume with zeros in place of its content. We saw that from a function that had not saved the volume itself, and do
  not know whether it can happen once a sandbox has ended. So when a program has ended well, its sandbox writes down the hash of each file in `{out}`, and `fetch` fails until what it got is the same. What is left by a program that did not end well has no such hashes, but a checkpoint has its own in `DONE`.
- Files in `{out}` lose the permission to execute, but keep it where a kept output is mounted at Modal. `fetch` fails if there are links, or names that differ only in a way that this machine does not see, such as `A` and `a` on a Mac.
- We could not make a sandbox wait for a machine, so we do not know whether Modal's own limit counts that time. If it does, a program can end early,
  with the reason `timeout`.

## The door

A project can be on another machine, its host. `stack door <agent>` there answers one request from standard input, and ends. SSH starts it as the
forced command of the agent's key, so Stack has no server, no tokens and no encryption of its own. On the agent's machine
`STACK_HOME=ssh://…` makes `src/door.rs` send each command there with the `ssh` in `PATH`.

A request is one line, at most 4 MiB, and each answer is the line that `--json` prints:

```
{"v":1,"op":"run","in":{"experiment":{…},"key":"k"}}
```

| op | in | data |
|---|---|---|
| `plan`, `run`, `submit`, `audit`, `status`, `logs`, `stop`, `why` | as over MCP, but an experiment or recipe is never a path. `logs` takes `bytes` | as over MCP |
| `put` | `{files}`: `path`, `sha256`, `size` and `exec` of each, in byte order of the path | that of `stack put` if the host has the artifact and its files are what its name says. Or else `{send}`: then the bytes of all files follow in this order, and the end of the input, and then comes the answer |
| `read` | `{name}`: a measurement or an artifact | `{files}`, and after the line their bytes in this order |

| Promise | How it is kept |
|---|---|
| The agent is who its key says | The name is the argument of `stack door`. No field and no variable changes it |
| Only names reach the store | A name is 64 hex digits or a run. Anything else is refused before a file is looked for |
| Nothing of an agent runs on the host | The place is `modal` or a backend that a policy names, and never `local`. An engine or scorer is built in, or is one that a sealed policy or exam names. This is checked on the experiment that is then started, after runs in it became artifacts. An audit starts the anchor and the best version, which were both on the host before |
| Agents bring nothing from the Hub | The client refuses `hf://…`, and the door knows no such request, because the host would download for whoever has a key. An artifact that its owner put from there can be used by its name, and is refused in `read` while its files are not on the host |
| Nobody sees questions of an exam | `judge/` is reached by no request. An artifact that is the pool of a sealed exam is refused in `read` and everywhere in an experiment |
| A `put` is whole or nothing | The list is checked first. The files are made in a new directory, each as long as it will be, and that becomes the artifact only if it then holds exactly what the list says. What a killed door left is removed by the next `put` |
| The disk does not fill up | Before a `put`, `run` or `submit` all of `.stack` is measured, with 4 KiB for each file and directory. Files on their way count in full, and only one `put` at a time is given its room. What a job writes is not limited, but no run starts after it |

The client puts the files that an experiment names, replaces their paths by names, and keeps `answers` of a measurement in `~/.cache/stack`. It waits for a
run in connections of at most 50 seconds. A connection that ends without an answer is `unreachable`, which says nothing about whether the request arrived;
`run` and `submit` give the same run again, and `put` the same artifact.

The tests use a stand-in for `ssh` that starts the door (`tests/door.rs`). What SSH itself must refuse, which is a shell, a tunnel,
a terminal and `scp`, is tried with a real server by `scripts/ci/door.sh`. The Linux job of CI runs it.

## Files

`.stack/` is in the directory where `stack init` was run. A command finds it from any directory below, and from a linked git
worktree in the main one. `STACK_HOME` names another.

```
work.jsonl, judge.jsonl      the two histories
artifacts/<name>/            files, with one record in artifacts/<name>.json and their origin in artifacts/<name>.origin
runs/<home>-<run>-<launch>/  what a launch on this machine wrote
runs/<run>.log               what the driver of a run had to say
judge/                       seeds, exam items with their answers, evidence
backends/<name>              the program of a backend of one's own
```

## What this does not protect against

On one machine and under one user every guard is a record, not a wall, unless agents have only [the door](#the-door): a program can read `judge/` and write either history. Such
results are marked **self-judged** for good. Nothing on macOS ends a program for certain if it leaves its session and hides its
environment; what is found is ended, and what is not found is reported. If the process that holds a program on this machine is
killed, the program itself still ends at its time limit, and what it started ends when the next command looks.
