# Agent skills

Some tools ship an agent skill: a directory with a `SKILL.md` describing how to use the tool.
Stack looks for skills inside the store entry of each release `stack.lock` pins, under the
skills directory that release's lock entry names (`skills_dir`). It lists the skills of exactly
those releases, returns one over MCP, and can link them into a directory agents read.

No tool in Stack's catalog declares a skills directory yet, so for now every installed release
is listed as `no_skill`. fnox's release archives hold only its binary, so its skill is not
installed with it; read it in [fnox's repository](https://github.com/jdx/fnox). It never runs or interprets a skill; a skill is the tool's
own documentation at that release.

## Listing skills

`stack inspect --json`, `stack compile --json` and MCP `stack_inspect` report `skills`, one
entry per pinned tool and preset service tool, and one per skill when a release ships several:

```json
"skills": [
  { "tool": "fnox", "version": "1.52.0", "origin": "project", "status": "no_skill" },
  { "tool": "git", "version": null, "origin": "project", "status": "no_skill",
    "reason": "`system` names no release, so no skill can be matched to one" },
  { "tool": "postgres", "version": "17.12", "origin": "project", "services": ["db"], "status": "not_installed",
    "reason": "the pinned release is not installed; run `stack install`" }
]
```

An `available` entry adds `name`, `directory` and `entrypoint`: absolute paths inside the
release's store entry.

| Status | Meaning |
|---|---|
| `available` | the pinned release is installed and ships this skill |
| `no_skill` | the pinned release is installed and ships no usable skill, or the tool is `system` or `path:` and names no release (`reason` says why) |
| `not_installed` | the pinned release is not installed on this machine; `stack install` installs it |
| `unavailable` | stack could not tell: nothing pinned yet, the store could not be read, or this machine's build cannot be named (its C library is unknown) |

Stack reads only the store entries of the releases `stack.lock` pins, and runs nothing, so the
answer is the same in a fresh worktree. Nothing is installed or written into the project.

Without `stack.lock` nothing is pinned and every entry is `unavailable`. When an entry cannot be
established, `warnings` carries `skills_unavailable` with the reason, and the command still
succeeds.

`stack inspect --all-skills` (MCP `all_skills: true`) is accepted and ignored until Stack 0.3.0:
it listed the skills of the supervisor Stack 0.1.23 and earlier pinned, which Stack no longer
installs.

## Reading a skill

`stack skill <tool> [--name N]` prints the skill's text (`--json` returns the object below);
over MCP, `stack_skill { tool, name }` returns `{ tool, version, name, entrypoint, bytes, text }` for one
`available` skill from `skills`. `name` may be left out when the tool has exactly one available
skill; with several, the `usage` error lists their names. The MCP server's instructions
mention it, so agents find it without being told.

Stack returns the text as the release ships it, without edits.

| Error | When |
|---|---|
| `skill_not_found` | not listed as `available` in `skills`: unknown tool or name, a release that is not installed or ships no such skill, or a listing that was unavailable |
| `skill_unreadable` | the entrypoint is no longer a regular file inside the release (checked again when read, links not followed), cannot be read, or is not UTF-8 |
| `skill_too_large` | `SKILL.md` is larger than 64 KiB; read the `entrypoint` file directly |

## Linking skills into the project

To have `stack up` and `stack install` link skills where your agent looks for them:

```toml
# stack.toml (project only; a bundle cannot set it)
[skills]
dir = ".claude/skills"
```

Each `available` skill is linked to `<dir>/<name>`, and the links are recorded in
`<dir>/.stack-skills.json`.

- The links point into Stack's store on this machine, so in a Git checkout Stack lists them in
  a `.gitignore` of its own in that directory. Skills you add there yourself stay visible.
- Stack only replaces or removes a link it made that still points where it left it. Anything
  else at that name is left alone and reported under `kept`.
- If two releases ship a skill with the same name, neither is linked (`skipped`).
- Links to skills that are no longer available are removed (`pruned`).
- `dir` must be a relative path inside the project, outside `.stack` and `.git`, with no
  symbolic link along the way (`invalid_path`).
- Problems in this step are warnings. They never fail `up` or `install`.

[All docs](../README.md)
