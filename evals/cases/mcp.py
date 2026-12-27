"""The MCP server: protocol, tools, agreement with the CLI, checkout selection and shutdown."""
import json
import os
from pathlib import Path
import shutil
import signal
import urllib.parse

from cases.common import FIELDS, alive, compiled, envelope, written
from harness import REDIS, Mcp, case, check, wait_until

GUIDE = Path(__file__).resolve().parents[2] / "docs/user/agents.md"
CORE = {"stack_up", "stack_status", "stack_run", "stack_exec", "stack_restart", "stack_logs", "stack_down", "stack_ps"}
SNAPSHOTS = {"stack_snapshot_save", "stack_snapshot_restore", "stack_snapshot_list", "stack_snapshot_rm"}
FULL = CORE | SNAPSHOTS | {"stack_mv", "stack_inspect", "stack_compile", "stack_install", "stack_renew", "stack_gc",
                           "stack_doctor", "stack_skill", "stack_init", "stack_errors", "stack_env"}
UNSCOPED = SNAPSHOTS | {"stack_gc", "stack_ps", "stack_mv"}
READ_ONLY = {"stack_status", "stack_inspect", "stack_logs", "stack_skill", "stack_doctor", "stack_ps", "stack_env",
             "stack_errors", "stack_snapshot_list"}
DESTRUCTIVE = {"stack_up", "stack_run", "stack_down", "stack_gc", "stack_snapshot_restore", "stack_snapshot_rm"}
IDEMPOTENT = {"stack_up", "stack_down", "stack_compile", "stack_install"}
FLEET = "project:boolean labels:object"
TIMEOUT = "timeout_secs:integer timeout:string"
ARGUMENTS = {
    "stack_compile": "update:boolean locked:boolean reassign_ports:boolean",
    "stack_down": f"stop_supervisor:boolean purge:boolean forget_unrecorded:boolean {FLEET}",
    "stack_exec": f"command!:array require:array require_all:boolean secrets:array install:boolean clean_env:boolean up:boolean ttl:string {TIMEOUT}",
    "stack_gc": "reclaim_data:boolean dry_run:boolean", "stack_init": "tools:array services:array detect:boolean",
    "stack_inspect": "all_skills:boolean",
    "stack_logs": f"service:string tail:integer since_start:boolean since:string grep:string ignore_case:boolean cursor:string {FLEET}",
    "stack_mv": "from!:string to!:string", "stack_ps": f"no_size:boolean state:string worktrees:boolean {FLEET}", "stack_renew": "ttl:string",
    "stack_restart": f"services:array changed:boolean {TIMEOUT}",
    "stack_run": f"task!:string args:array clean_env:boolean up:boolean ttl:string prepared:boolean replace_stale:boolean {TIMEOUT}",
    "stack_skill": "tool!:string name:string", "stack_snapshot_restore": "name!:string", "stack_snapshot_rm": "name!:string",
    "stack_snapshot_save": "name!:string services:array packed:boolean force:boolean", "stack_status": f"all:boolean {FLEET}",
    "stack_up": "ttl:string owner_pid:integer owner_ancestor:string reassign_ports:boolean no_init:boolean reinit:array from_snapshot:string "
                f"prepared:boolean replace_stale:boolean labels:object {TIMEOUT}"}
BARE = '[tasks.hello]\nservices = []\nrun = "echo hello"\n'
PING = REDIS + '''[tasks.ping]
services = ["redis"]
run = 'valkey-cli -u "$REDIS_URL" ping'
'''
FILL = REDIS + '''init = ["fill"]
[tasks.fill]
services = ["redis"]
inputs = ["value"]
run = 'valkey-cli -u "$REDIS_URL" set filled "$(cat value)"'
''' + BARE


def ready(box, toml=BARE, name="p", files=None):
    """A compiled project."""
    return compiled(box, box.project(name, toml, files))


def begin(client, tool, /, meta=None, **arguments):
    """Send a tool call without waiting and return its id."""
    return client.begin("tools/call", {"name": tool, "arguments": arguments, **({"_meta": meta} if meta else {})})


def outcome(message):
    """The envelope a tool call was answered with, which must say the same as text, as structure and in `isError`."""
    check("result" in message, f"a protocol error instead of a result: {message}")
    result = message["result"]
    value = envelope(result["structuredContent"])
    check(json.loads(result["content"][0]["text"]) == value and result.get("isError", False) == (not value["ok"]), f"the forms disagree: {result}")
    return value


def raw(client, line):
    """Write one raw line and return the next message."""
    client.child.stdin.write(line + b"\n")
    return client.read()


def ask(client, tool, /, **arguments):
    """The envelope of a tool call; unlike `Mcp.call` it can pass `timeout` and `tool` arguments."""
    return outcome(client.answer(begin(client, tool, **arguments), 120))


def refused(client, code, tool, /, **arguments):
    """Require a tool call to fail with a Stack error code."""
    value = ask(client, tool, **arguments)
    check(not value["ok"] and value["error"]["code"] == code, f"{tool} {arguments}: expected {code}, got {value}")
    return value["error"]


def good(client, tool, /, **arguments):
    """The data of a tool call that must succeed."""
    value = ask(client, tool, **arguments)
    check(value["ok"], f"{tool} {arguments}: {value}")
    return value["data"]


def tools(client):
    """The tools a server lists, by name."""
    return {tool["name"]: tool for tool in client.request("tools/list")["result"]["tools"]}


@case("mcp.handshake")
def _(box):
    """The server speaks each documented revision, answers others with the newest, and serves its guide."""
    newest = "2025-11-25"
    for asked in (newest, "2025-06-18", "2025-03-26", "2024-11-05", "1999-01-01"):
        client = Mcp(box, (), None, asked)
        result = client.info["result"]
        check(result["protocolVersion"] == (newest if asked == "1999-01-01" else asked), f"{asked}: {result['protocolVersion']}")
        check("tools" in result["capabilities"] and result["instructions"], f"{asked}: {result}")
        check(client.request("ping")["result"] == {}, f"{asked}: ping")
    check(result["serverInfo"]["version"] == box.stack("--version").ok().out.split()[-1], "the server reports another version")
    listed = client.request("resources/list")["result"]["resources"]
    check("stack://guide" in [r["uri"] for r in listed], f"resources: {listed}")
    text = client.request("resources/read", {"uri": "stack://guide"})["result"]["contents"][0]["text"]
    missing = [line for line in GUIDE.read_text().splitlines() if line.startswith("#") and line not in text.splitlines()]
    check(not missing and all(name in text for name in FULL), f"the guide is not the whole agents page: {missing}")
    check("error" in client.request("resources/read", {"uri": "stack://other"}), "an unknown resource was served")
    check("result" in client.request("logging/setLevel", {"level": "warning"}), "logging/setLevel failed")


@case("mcp.tool_lists")
def _(box):
    """Each profile, scoped or not, lists exactly its documented tools with closed schemas and true annotations."""
    scope = box.project("p", BARE)
    full = tools(box.mcp())
    check(set(full) == FULL, f"full differs by {set(full) ^ FULL}")
    for name, tool in full.items():
        hints = tool["annotations"]
        schema, promised = tool["inputSchema"], set(tool["outputSchema"]["required"])
        check(tool["description"] and hints["title"] and promised == set(FIELDS), f"{name}: {tool}")
        check(schema["additionalProperties"] is False, f"{name} accepts unknown arguments")
        wanted = dict(entry.split(":") for entry in ["dir:string", *ARGUMENTS.get(name, "").split()])
        found = {key: schema["properties"].get(key.strip("!"), {}).get("type") for key in wanted}
        check(found == wanted, f"{name} arguments: {found}")
        check(set(schema.get("required") or []) == {key[:-1] for key in wanted if key.endswith("!")}, f"{name} requires {schema.get('required')}")
        check(bool(hints.get("readOnlyHint")) == (name in READ_ONLY), f"{name} readOnlyHint: {hints}")
        check(name not in IDEMPOTENT or hints.get("idempotentHint") is True, f"{name} idempotentHint: {hints}")
        check((hints.get("destructiveHint") is True) == (name in DESTRUCTIVE), f"{name} destructiveHint: {hints}")
    core = tools(box.mcp("--profile", "core"))
    check(set(core) == CORE and not any("outputSchema" in t for t in core.values()), f"core: {sorted(core)}")
    check(set(tools(box.mcp("--scope", scope))) == FULL - UNSCOPED, "a scoped server lists the wrong tools")
    check(set(tools(box.mcp("--scope", scope, "--profile", "core"))) == CORE - UNSCOPED, "a scoped core server lists the wrong tools")


@case("mcp.daily_loop")
def _(box):
    """The core profile starts, checks, uses, restarts, reads and stops a checkout, naming it in each result."""
    path = ready(box, PING)
    client = box.mcp("--profile", "core")
    here = dict(dir=str(path))
    before = good(client, "stack_up", ttl="30m", labels={"agent": "one"}, **here)
    check(before["lease"]["ttl_secs"] == 1800 and before["checks"][0]["ready"], f"up: {before}")
    envelope = client.call("stack_status", **here)
    check(envelope["passed"] and envelope["project"] == str(path) and envelope["data"]["healthy"], f"status: {envelope}")
    check(good(client, "stack_run", task="ping", **here)["stdout"] == "PONG\n", "run did not reach the service")
    failed = client.call("stack_exec", command=["sh", "-c", "echo out; echo err >&2; exit 7"], **here)
    data = failed["data"]
    check(failed["ok"] and not failed["passed"], f"exec: {failed}")
    check((data["exit_code"], data["stdout"], data["stderr"]) == (7, "out\n", "err\n"), f"exec: {data}")
    check(good(client, "stack_logs", service="redis", **here)["lines"], "no logs")
    good(client, "stack_restart", services=["redis"], **here)
    after = good(client, "stack_status", **here)["checks"][0]
    check(after["ready"] and after["pid"] != before["checks"][0]["pid"], "restart kept the old process")
    mine = good(client, "stack_ps", labels={"agent": "one"})["checkouts"]
    check([(c["path"], c["state"]) for c in mine] == [(str(path), "running")], f"ps: {mine}")
    check(good(client, "stack_down", **here)["confirmed"] and not alive(after["pid"]), "down left the service running")
    check(good(client, "stack_status", **here)["started"] is False, "status says a stopped checkout is started")


@case("mcp.project_tools")
def _(box):
    """A project can be created, compiled, installed, inspected, diagnosed and renewed over MCP alone."""
    path = box.root / "new"
    path.mkdir()
    box.checkouts.append(path)
    client = box.mcp()
    here = dict(dir=str(path))
    good(client, "stack_init", services=["redis"], **here)
    check("redis" in (path / "stack.toml").read_text(), "stack.toml does not have the service")
    port = good(client, "stack_compile", **here)["ports"]["redis"]
    check((path / "stack.lock").exists(), "compile wrote no lock")
    good(client, "stack_install", **here)
    check(good(client, "stack_inspect", **here)["ports"]["redis"] == port, "inspect reports another port")
    check(any(entry["name"] == "git" and entry["ok"] for entry in good(client, "stack_doctor", **here)), "doctor did not check git")
    env = good(client, "stack_env", **here)
    check(env["withheld"][0]["service"] == "redis" and env["env"]["STACK_PROJECT"] == str(path), f"env: {env}")
    good(client, "stack_up", ttl="10m", **here)
    good(client, "stack_renew", ttl="1h", **here)
    check(good(client, "stack_status", **here)["lease"]["ttl_secs"] == 3600, "renew did not change the lease")
    check(good(client, "stack_env", **here)["env"]["REDIS_URL"].endswith(f":{port}"), "env has another port")
    check(good(client, "stack_errors") == box.stack("errors", "--json").data, "stack_errors differs from the CLI")
    refused(client, "skill_not_found", "stack_skill", tool="redis", **here)


@case("mcp.shared_data_tools")
def _(box):
    """Snapshots, prepared startup, `stack_mv` and `stack_gc` act on data as their CLI commands do."""
    path = ready(box, FILL, files={"value": "one"})
    client = box.mcp()
    here = dict(dir=str(path))

    def redis(where, *words):
        command = ["sh", "-c", 'valkey-cli -u "$REDIS_URL" "$@"', "_", *words]
        return good(client, "stack_exec", command=command, dir=str(where))["stdout"].strip()

    good(client, "stack_up", prepared=True, **here)
    redis(path, "set", "k", "saved")
    good(client, "stack_snapshot_save", name="s", **here)
    redis(path, "set", "k", "later")
    refused(client, "snapshot_exists", "stack_snapshot_save", name="s", **here)
    names = {entry["name"] for entry in good(client, "stack_snapshot_list", **here)["snapshots"]}
    check("s" in names and len(names) == 2, f"list: {names}")
    good(client, "stack_snapshot_restore", name="s", **here)
    check(redis(path, "get", "k") == "saved", "restore did not bring the data back")
    (path / "value").write_text("two")
    refused(client, "init_stale", "stack_run", task="hello", up=True, prepared=True, **here)
    good(client, "stack_run", task="hello", up=True, prepared=True, replace_stale=True, **here)
    check((redis(path, "get", "filled"), redis(path, "exists", "k")) == ("two", "0"), "replace_stale kept old data")
    good(client, "stack_down", purge=True, **here)
    good(client, "stack_up", from_snapshot="s", **here)
    check(redis(path, "get", "k") == "saved", "from_snapshot did not fill the database")
    good(client, "stack_snapshot_rm", name="s", **here)
    refused(client, "snapshot_not_found", "stack_snapshot_rm", name="s", **here)
    good(client, "stack_down", **here)
    moved = box.root / "moved"
    path.rename(moved)
    box.checkouts.append(moved)
    good(client, "stack_mv", **{"from": str(path), "to": str(moved)})
    good(client, "stack_up", ttl="1s", dir=str(moved))
    check(redis(moved, "get", "k") == "saved", "stack_mv lost the data")
    wait_until(lambda: good(client, "stack_ps")["checkouts"][0]["lease"]["expired"], message="the lease never expired")
    check(good(client, "stack_gc", dry_run=True)["would_reclaim"][0]["project"] == str(moved), "gc does not plan to stop it")
    check(good(client, "stack_gc")["reclaimed"][0]["stopped"], "gc did not stop the expired session")
    check(not good(client, "stack_status", dir=str(moved))["started"], "the expired session still runs")


@case("mcp.errors_match_cli")
def _(box):
    """The same mistake gives the same code, retry advice and next step over MCP and from the CLI."""
    path = ready(box, PING)
    empty, unlocked = box.project("empty"), box.project("unlocked", BARE)
    calls = [
        ("unknown_task", path, ["run", "nope"], "stack_run", dict(task="nope")),
        ("service_unavailable", path, ["run", "ping"], "stack_run", dict(task="ping")),
        ("unknown_service", path, ["exec", "--require", "nope", "--", "true"], "stack_exec", dict(command=["true"], require=["nope"])),
        ("command_not_found", path, ["exec", "--", "no-such-program"], "stack_exec", dict(command=["no-such-program"])),
        ("timed_out", path, ["exec", "--timeout", "1s", "--", "sleep", "20"], "stack_exec", dict(command=["sleep", "20"], timeout="1s")),
        ("invalid_secret", path, ["exec", "--secret", "lower", "--", "true"], "stack_exec", dict(command=["true"], secrets=["lower"])),
        ("no_session", path, ["renew"], "stack_renew", {}),
        ("unknown_service", path, ["logs", "nope"], "stack_logs", dict(service="nope")),
        ("snapshot_not_found", path, ["snapshot", "restore", "nope"], "stack_snapshot_restore", dict(name="nope")),
        ("snapshot_not_found", path, ["up", "--from-snapshot", "nope"], "stack_up", dict(from_snapshot="nope")),
        ("snapshot_failed", path, ["snapshot", "save", "s"], "stack_snapshot_save", dict(name="s")),
        ("init_invalid", path, ["up", "--reinit", "redis"], "stack_up", dict(reinit=["redis"])),
        ("project_exists", path, ["init"], "stack_init", {}),
        ("skill_not_found", path, ["skill", "redis"], "stack_skill", dict(tool="redis")),
        ("usage", path, ["up", "--ttl", "banana"], "stack_up", dict(ttl="banana")),
        ("usage", path, ["up", "--replace-stale"], "stack_up", dict(replace_stale=True)),
        ("manifest_missing", empty, ["status"], "stack_status", {}),
        ("lock_outdated", unlocked, ["run", "hello"], "stack_run", dict(task="hello")),
        ("dir_not_found", box.root / "absent", ["status"], "stack_status", {}),
    ]
    client = box.mcp()
    for code, where, args, tool, arguments in calls:
        ours = refused(client, code, tool, dir=str(where), **arguments)
        theirs = box.stack("-C", where, args[0], "--json", *args[1:]).fails(code).json["error"]
        for field in ("retryable", "next"):
            check(ours.get(field) == theirs.get(field), f"{tool} {arguments} {field}: MCP {ours.get(field)}, CLI {theirs.get(field)}")
    ours = refused(client, "mv_nothing_recorded", "stack_mv", **{"from": str(box.root / "absent"), "to": str(path)})
    theirs = box.stack("mv", box.root / "absent", path, "--json").fails("mv_nothing_recorded").json["error"]
    check(ours["retryable"] == theirs["retryable"], "stack_mv gives other retry advice")


@case("mcp.arguments_are_checked")
def _(box):
    """Unknown tools and unknown, mistyped, missing or conflicting arguments are refused before anything runs."""
    path = ready(box)
    client = box.mcp()
    here = dict(dir=str(path))
    touch = ["touch", str(path / "ran")]
    refused(client, "unknown_tool", "stack_nope")
    refused(box.mcp("--profile", "core"), "unknown_tool", "stack_gc")
    bad = [dict(command=touch, required=["x"]), dict(command=f"touch {path}/ran"), dict(command=[]), dict(), dict(command=touch, up="yes"),
           dict(command=touch, timeout="5s", timeout_secs=5), dict(command=touch, timeout_secs="5"), dict(command=touch, timeout="soon")]
    for arguments in bad:
        refused(client, "usage", "stack_exec", **arguments, **here)
    check("secrets" in refused(client, "usage", "stack_exec", command=touch, secret=["A"], **here)["hint"], "no hint at the right name")
    refused(client, "usage", "stack_up", no_init=True, reinit=["x"], **here)
    check(not (path / "ran").exists(), "a refused call ran its command")
    good(client, "stack_exec", command=touch, timeout=None, require=None, **here)
    check((path / "ran").exists(), "null did not count as omitted")


@case("mcp.malformed_messages")
def _(box):
    """Broken messages get the standard JSON-RPC errors, batches only work in 2025-03-26, and the session goes on."""
    client = box.mcp()
    lines = {b"{bad": -32700, b'"text"': -32600, b'{"jsonrpc":"2.0","id":901}': -32600, b"x" * (4 * 1024 * 1024 + 1): -32600,
             b'[{"jsonrpc":"2.0","id":902,"method":"ping"}]': -32600, b'{"jsonrpc":"2.0","id":903,"method":"no/such"}': -32601}
    for line, code in lines.items():
        answer = raw(client, line)
        check(answer["error"]["code"] == code, f"{line[:60]}: {answer}")
        check(client.request("ping")["result"] == {}, f"the session ended after {line[:60]}")
    nameless = client.request("tools/call", {"arguments": {}})
    check("error" in nameless or nameless["result"]["isError"], f"a call without a name succeeded: {nameless}")
    client.notify("notifications/unknown")
    check(client.request("ping")["result"] == {} and client.finish() == 0, "the session did not end well after an unknown notification")
    batch = json.dumps([{"jsonrpc": "2.0", "id": n, "method": "ping"} for n in ("a", "b")]).encode()
    answers = raw(Mcp(box, (), None, "2025-03-26"), batch)
    check({a["id"] for a in answers} == {"a", "b"} and all(a["result"] == {} for a in answers), f"batch: {answers}")


@case("mcp.finds_the_checkout")
def _(box):
    """`dir` must be absolute and is searched upward; a command runs in the subdirectory it was given."""
    path = ready(box)
    (path / "sub/deep").mkdir(parents=True)
    client = box.mcp()
    refused(client, "usage", "stack_status")
    refused(client, "usage", "stack_status", dir="p")
    envelope = client.call("stack_exec", command=["/bin/pwd"], dir=str(path / "sub/deep"))
    check(envelope["project"] == str(path) and envelope["data"]["stdout"].strip() == str(path / "sub/deep"), f"{envelope}")
    created = client.call("stack_init", dir=str(path / "sub"))
    check(created["ok"] and (path / "sub/stack.toml").exists(), f"stack_init searched upward: {created}")


@case("mcp.roots")
def _(box):
    """A single client root stands in for `dir`, an explicit `dir` wins, several are refused, and changes are followed."""
    first, second = ready(box, name="one root"), ready(box, name="two")
    client = box.mcp(roots=[urllib.parse.quote(str(first))])
    check(client.call("stack_inspect")["project"] == str(first), "the root was not used")
    check(client.call("stack_inspect", dir=str(second))["project"] == str(second), "an explicit dir did not win")
    client.roots = [str(second)]
    client.notify("notifications/roots/list_changed")
    wait_until(lambda: client.call("stack_inspect").get("project") == str(second), message="the changed root was never used")
    client.roots = [str(second), urllib.parse.quote(str(first))]
    client.notify("notifications/roots/list_changed")
    wait_until(lambda: not client.call("stack_inspect")["ok"], message="one of two roots was picked")
    refused(client, "usage", "stack_inspect")


@case("mcp.scope")
def _(box):
    """A scoped server acts only inside its directory and refuses shared, fleet and replaced targets."""
    path, outside = ready(box, PING), ready(box, REDIS, name="q")
    fleet = box.mcp()
    expired = good(fleet, "stack_up", ttl="1s", dir=str(outside))["checks"][0]["pid"]
    inner, locked = path / "inner", path / "locked"
    for folder in (inner, locked):
        folder.mkdir()
    (inner / "stack.toml").symlink_to(outside / "stack.toml")
    (locked / "stack.toml").write_text((outside / "stack.toml").read_text())
    (locked / "stack.lock").symlink_to(outside / "stack.lock")
    for profile in ((), ("--profile", "core")):
        client = box.mcp("--scope", path, *profile)
        check(client.call("stack_status")["project"] == str(path), "the scope is not the default checkout")
        for tool in UNSCOPED:
            refused(client, "scope_denied", tool, **({"name": "s"} if tool in SNAPSHOTS - {"stack_snapshot_list"} else {}))
        for where in (outside, box.root, path / "../q", inner, locked):
            refused(client, "scope_denied", "stack_exec", command=["touch", str(box.root / "ran")], dir=str(where))
        for tool, arguments in (("stack_up", dict(prepared=True)), ("stack_up", dict(prepared=True, replace_stale=True)),
                                ("stack_up", dict(from_snapshot="s")), ("stack_run", dict(task="ping", up=True, prepared=True)),
                                ("stack_status", dict(all=True)), ("stack_status", dict(project=True)),
                                ("stack_logs", dict(labels={"a": "b"})), ("stack_down", dict(project=True))):
            refused(client, "scope_denied", tool, **arguments)
    check(not (box.root / "ran").exists() and not good(client, "stack_status")["started"], "a refused call acted")
    lease = lambda: next(c["lease"] for c in good(fleet, "stack_ps")["checkouts"] if c["path"] == str(outside))
    wait_until(lambda: lease()["expired"], message="the lease never expired")
    good(client, "stack_up", labels={"a": "b"})
    check(alive(expired), "a scoped `up` stopped an expired session outside its scope")
    check(good(client, "stack_run", task="ping")["stdout"] == "PONG\n", "the scoped checkout does not work")
    good(client, "stack_down")
    path.rename(box.root / "aside")
    shutil.copytree(box.root / "aside", path, symlinks=True)
    refused(client, "scope_denied", "stack_status")
    box.stack("mcp", "--scope", path, "--allow-host-purge", input="").fails(exit_code=2)


@case("mcp.host_purge_needs_consent")
def _(box):
    """Purging by label is refused unless the server allows it; purging one's own project always works."""
    path = ready(box, REDIS)
    client = box.mcp()
    here = dict(dir=str(path))

    def start():
        pid = good(client, "stack_up", labels={"team": "x"}, **here)["checks"][0]["pid"]
        return pid, Path(good(client, "stack_ps")["checkouts"][0]["services"][0]["data_dir"])

    pid, folder = start()
    refused(client, "host_purge_disabled", "stack_down", labels={"team": "x"}, purge=True)
    refused(client, "host_purge_disabled", "stack_down", labels={"team": "x"}, purge=True, **here)
    check(alive(pid) and folder.is_dir(), "a refused purge acted")
    good(client, "stack_down", project=True, purge=True, **here)
    check(not alive(pid) and not folder.exists(), "a project purge kept the service or its data")
    pid, folder = start()
    good(client, "stack_down", labels={"team": "x"})
    check(not alive(pid) and folder.is_dir(), "a plain label down should stop and keep the data")
    pid, folder = start()
    good(box.mcp("--allow-host-purge"), "stack_down", labels={"team": "x"}, purge=True)
    check(not alive(pid) and not folder.exists(), "an allowed purge kept the service or its data")


@case("mcp.secrets")
def _(box):
    """Declared grants arrive redacted, and an ad-hoc request for a stored key is refused before running."""
    path = ready(box, '[tasks.leak]\nservices = []\nsecrets = ["API_KEY"]\nrun = \'echo "got $API_KEY"; printf %s "$API_KEY" | wc -c\'\n')
    value = "swordfish-over-mcp"
    box.stack("secrets", "set", "API_KEY", cwd=path, input=value).ok()
    client = box.mcp()
    answer = client.answer(begin(client, "stack_run", task="leak", dir=str(path)))
    words = outcome(answer)["data"]["stdout"].split()
    check(words[0] == "got" and words[-1] == str(len(value)) and len(words) > 2, f"the task did not get the value: {answer}")
    check(value not in json.dumps(answer), "the response shows the value")
    refused(client, "secret_unsupported", "stack_exec", command=["touch", "ran"], secrets=["API_KEY"], dir=str(path))
    check(not (path / "ran").exists(), "a refused grant ran the command")
    check(not any("secret" in name for name in tools(client)), "a tool manages the secret store")


@case("mcp.concurrent_calls")
def _(box):
    """Different checkouts run at once, one checkout runs in order, and the server answers `ping` meanwhile."""
    paths = [ready(box, name=name) for name in ("a", "b")]
    client = box.mcp()
    meet = 'touch "$1"; until [ -e "$2" ]; do sleep 0.02; done; echo "$1"'
    marks = [str(box.root / name) for name in ("mark-a", "mark-b")]
    first = begin(client, "stack_exec", command=["sh", "-c", meet, "_", marks[0], marks[1]], dir=str(paths[0]), timeout="20s")
    wait_until(lambda: os.path.exists(marks[0]), message="the first call never ran")
    check(client.request("ping")["result"] == {} and len(tools(client)) == len(FULL), "the server is blocked by a call")
    second = begin(client, "stack_exec", command=["sh", "-c", meet, "_", marks[1], marks[0]], dir=str(paths[1]), timeout="20s")
    for serial, mark, path in ((first, marks[0], paths[0]), (second, marks[1], paths[1])):
        value = outcome(client.answer(serial))
        check(value["data"]["stdout"].strip() == mark and value["project"] == str(path), f"mixed up: {value}")
    order = ["sh", "-c", 'sleep "$1"; echo "$2" >>order', "_"]
    calls = [begin(client, "stack_exec", command=[*order, "0.2" if n == 0 else "0", str(n)], dir=str(paths[0])) for n in range(8)]
    calls += [begin(client, "stack_exec", command=["true"], dir=str(paths[1])) for _ in range(16)]
    check(all(outcome(client.answer(serial))["passed"] for serial in calls), "a queued call failed")
    check(client.finish() == 0, "the server did not end well")
    check((paths[0] / "order").read_text().split() == [str(n) for n in range(8)], "calls for one checkout ran out of order")


@case("mcp.cancel_timeout_progress")
def _(box):
    """A cancelled call dies unanswered, a timed-out one returns its output, and progress goes to its token."""
    path = ready(box, REDIS)
    client = box.mcp()
    here = dict(dir=str(path))
    sleeper = ["sh", "-c", "echo $$ >pid; echo partial; sleep 60"]
    cancelled = begin(client, "stack_exec", command=sleeper, **here)
    pid = int(written(path / "pid"))
    client.cancel(cancelled)
    wait_until(lambda: not alive(pid), message="the cancelled command still runs")
    error = refused(client, "timed_out", "stack_exec", command=sleeper, timeout_secs=1, **here)
    check("partial" in json.dumps(error["details"]), f"timeout: {error}")
    check(error["details"][0]["cleanup"]["status"] == "confirmed" and not alive(written(path / "pid")), f"cleanup: {error}")
    check(outcome(client.answer(begin(client, "stack_up", meta={"progressToken": "tok"}, **here)))["ok"], "up failed")
    seen = [notice["params"] for notice in client.notices if notice["method"] == "notifications/progress"]
    counts = [entry["progress"] for entry in seen]
    check(seen and all(entry["progressToken"] == "tok" for entry in seen), f"progress: {seen}")
    check(counts == sorted(set(counts)), f"progress does not increase: {counts}")
    check(client.finish() == 0, "the server did not end well")


@case("mcp.queued_calls_keep_their_target")
def _(box):
    """A queued call stays with the checkout its link named when it was sent, and one cancelled in the queue never runs."""
    first, second = ready(box, name="a"), ready(box, name="b")
    link = box.root / "link"
    link.symlink_to(first)
    client = box.mcp()
    hold = begin(client, "stack_exec", command=["sh", "-c", "touch on; until [ -e go ]; do sleep 0.02; done"], dir=str(first))
    wait_until(lambda: (first / "on").exists(), message="the first call never ran")
    queued = begin(client, "stack_exec", command=["touch", "here"], dir=str(link))
    dropped = begin(client, "stack_exec", command=["touch", "dropped"], dir=str(first))
    client.request("ping")
    link.unlink()
    link.symlink_to(second)
    client.cancel(dropped)
    client.request("ping")
    (first / "go").touch()
    check(outcome(client.answer(hold))["passed"] and outcome(client.answer(queued))["project"] == str(first), "a queued call changed its checkout")
    check(client.finish() == 0, "the server did not end well")
    check((first / "here").exists() and not (second / "here").exists() and not (first / "dropped").exists(), "a queued call ran in the wrong place or after its cancellation")


@case("mcp.exit")
def _(box):
    """At end of input accepted calls finish and the server exits 0; on SIGTERM it ends its commands and exits 143."""
    path = ready(box)
    check(box.mcp().finish() == 0, "an idle server did not end well")
    client = box.mcp()
    call = begin(client, "stack_exec", command=["sh", "-c", "sleep 0.5; echo finished"], dir=str(path))
    check(client.finish() == 0 and outcome(client.answer(call))["data"]["stdout"] == "finished\n", "an accepted call was dropped")
    client = box.mcp()
    begin(client, "stack_exec", command=["sh", "-c", "echo $$ >pid; sleep 60"], dir=str(path))
    pid = int(written(path / "pid"))
    client.child.send_signal(signal.SIGTERM)
    check(client.child.wait(20) == 128 + signal.SIGTERM, f"SIGTERM exit {client.child.returncode}")
    wait_until(lambda: not alive(pid), message="a command outlived its server")
    check(not box.processes(), f"left running: {box.processes()}")
