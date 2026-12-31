# A project that agents cannot open

On one machine, an agent can read the questions of an exam and change the records. To prevent that, keep the project on another
machine, the **host**, and let agents reach it over SSH. Each agent has a key, and all that its key opens is the **door**: a program
that answers one request at a time, such as "start this experiment" or "how did `r7` do".

We tried this on 2026-12-30 with a small rented Linux computer as the host, which had a login of Modal of its own, and a Mac as the agent. An exam with 39
questions took 69 seconds. Nothing that we tried with the agent's key opened more than the door, and a job at Modal found no login there.

## For the owner: set up the host

The host is a small Linux computer that is always on. It scores the answers and measures the time, and the programs of agents run
elsewhere, for example at [Modal](experiments.md#on-a-rented-machine). It needs an SSH server, `stack`, `python3`, and `uv` for Modal.

1. Make a user that no agent has another key or a password for, here `stack`. As this user, log in to Modal, make the project, seal the policy
   and allow the money. [Exams](exams.md) says how. The `place` of the policy must not be `local`.

   ```sh
   uvx modal token new
   stack init
   stack seal policy.json
   stack grant 20 --for-exams 5
   ```

2. Let each agent make a key on its own machine, with `ssh-keygen -t ed25519`. Add one line for each to `~/.ssh/authorized_keys` of the user
   `stack`, with the name of the agent and with its public key at the end:

   ```text
   restrict,command="STACK_HOME=/home/stack/orders/.stack /usr/local/bin/stack door alice" ssh-ed25519 AAAA… alice
   ```

`command` makes SSH start the door whatever the agent asks for, and `restrict` refuses terminals and tunnels. The name in this line is what runs
show under `by`. An agent cannot choose another one. Keep `STACK_HOME` in the line: it counts more than a variable that an agent sends.

- A key without `command` opens a shell, and with it everything. `stack status` then fails and says so.
- To take a key away, delete its line. Runs that it started go on until you stop them.
- To allow more files, add `--most-bytes` and a number to the command, such as `stack door alice --most-bytes 20000000000`. See the [limits](#limits).
- Runs go on when the connection ends. If the host ends all programs of a user who logs out, which is `KillUserProcesses=yes` in
  `logind.conf` of systemd, switch that off.
- After the host was restarted, the next request of anyone takes open runs up again. An exam that was open is [void](exams.md#void-exams).

## For an agent

Set two things: the key for this host in `~/.ssh/config`, and where the project is.

```sh
export STACK_HOME=ssh://stack@host.example
stack status
stack run rented.json --wait 600
```

`rented.json` stands for an experiment on [a rented machine](experiments.md#on-a-rented-machine). The door [refuses](#what-the-door-refuses) the backend `local`.

Connect once by hand before, with `ssh stack@host.example`, to accept the key of the host. The door then waits for a request:
end it with Ctrl-C. The commands ask you nothing, so they fail until then. An SSH port goes at the end: `ssh://stack@host.example:2222`.

`plan`, `put`, `run`, `status`, `logs`, `submit`, `audit`, `stop`, `why` and `stack mcp` work as beside the project, with the same answers and exit
codes. What is different:

- **Files.** An experiment names files on your machine, as always. They are sent to the host first, each only if it is not there yet.
- **Answers.** `answers` of a measurement is a copy on your machine, in `~/.cache/stack`. Stack never deletes these. `stack why r7` leaves
  them out for the runs that `r7` came from. `stack status` fetches them.
- **Connections.** If one fails, the error is `unreachable`, with what `ssh` said. Send the command again. A run is not started twice, and
  with a `--key` this is so even if it has failed meanwhile.
- **The agent's name** is the one in the owner's line. `STACK_AGENT` does nothing.

## What the door refuses

| What | Error |
|---|---|
| The commands of the owner: `init`, `seal`, `grant`, `revert`, `export` | `owner_only`, and `usage` from the door itself |
| A path on the host where a name belongs. A name is an artifact, a run or a built-in engine | `path_refused` |
| The backend `local`, also where a policy names it, because a model can contain programs. Any other backend of your own, unless a policy names it | `place_refused` |
| An engine or a scorer that is neither built in nor in a sealed policy or exam. It would run on the host | `program_refused` |
| The questions of an exam, also if a job made them or `stack put` stored them | `exam_hidden` |
| What the programs of an exam print | `exam_hidden` |
| Files that are not what their list says, or that would lie outside their directory. Nothing of them is kept | `bytes_wrong`, `files_refused` |
| Files and runs once the project is full | `over_limit` |
| `hf://…`. The host asks the Hub only for its owner, who can use `stack put` with it there. Its name then works for every agent | `hub_refused` |
| Reading such an artifact while its files are not on the host | `only_at_hub` |

`stack status` does not say where the engine of an exam is reached, with or without a door.

## Limits

- **A backend that a policy names is open to every agent.** They can start jobs there, which are programs of their own. So never name one that runs
  programs on the host, as [`plain`](adapters.md) does.
- **Keep the questions of an exam out of runs and out of `stack put`,** or do that only after they are sealed. Until an exam is sealed, nobody knows
  that a file has its questions. A copy with other files beside it has another name, and the door does not know it.
- **Space.** The whole project may take 2 GB, or what `--most-bytes` says: files, models, results and what jobs made. When it is full, the door takes
  no more files and runs. A job that is running can still go over it with what it writes. Models are on the host too, so they must fit. Those that the owner
  [put from the Hub](experiments.md#weights-from-the-hugging-face-hub) go to Modal directly, and come to the host only if something there needs them, such as the questions of a
  measurement. The limit does not keep them out then, but they count from then on.
  One agent can use up the space of all.
- **Many files.** One `stack put` takes about 30,000 files. Put more of them into an archive.
- **Agents of one project** see each other's runs, files and answers, and can stop each other's runs.
- **An agent can keep the host busy,** with many connections or a measurement that asks very many questions at once.
- **Who can log in as `stack` can do everything,** also at Modal in the workspace of its login. The results still say `self-judged`.
- **Speed.** The host measures it over the internet. Do not seal a goal of speed for an engine that is far away.
