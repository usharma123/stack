# Secret grants

Check what a task can read and what Stack returns to an agent.

## Sub-features

A task gets its declared `DEPLOY_KEY` only. Captured stdout and stderr replace its value with `[redacted:DEPLOY_KEY]`. Missing, short and protected secrets fail, and malformed configuration yields a configuration error.

## How to get to it (user POV)

Use `stack run`, `stack exec`, their captured JSON forms, MCP and `stack doctor`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 10-secrets`. Stack installs the pinned fnox release in the fixture. The scenario checks captured output and selected files for synthetic values.

## Gotchas

Plain terminal output belongs to the command and contains the original value. Use only the fixture’s synthetic secrets.
