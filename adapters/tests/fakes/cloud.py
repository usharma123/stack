"""As much of Modal's client as `adapters/modal.py` uses, in memory. Nothing runs: a test says what became of a sandbox."""

import datetime
import types


class Error(Exception):
    pass


class NotFoundError(Error):
    pass


class SandboxTimeoutError(Error):
    pass


class ConflictError(Error):
    pass


class ConnectionError(Error):
    pass


class AlreadyExistsError(Error):
    pass


class ServiceError(Error):
    pass


class InternalError(Error):
    pass


class TimeoutError(Error):
    pass


class ResourceExhaustedError(Error):
    pass


class InvalidError(Error):
    pass


class StreamTerminatedError(Exception):
    """Of the library `grpclib`, which Modal's client is made with."""


class Stream:
    """What a sandbox reads, or what a command in it printed."""

    def __init__(self, sandbox=None, text=""):
        self.sandbox, self.text = sandbox, text

    def write(self, text):
        self.sandbox.answer("stdin")
        if self.sandbox.state == "terminated":
            raise ValueError("Sandbox has already finished")
        self.text += text

    def drain(self):
        self.sandbox.told, self.text = self.sandbox.told + [self.text], ""

    def read(self):
        return self.text


class Sandbox:
    def __init__(self, cloud, argv, asked):
        self.cloud, self.argv, self.asked = cloud, argv, asked
        self.object_id = f"sb-{len(cloud.sandboxes)}"
        self.told, self.cards, self.look, self.synced, self.unsaved, self.forgotten = [], "", 0, 0, [], False
        self.stdin = Stream(self)
        self.become("created")
        cloud.sandboxes.append(self)

    def become(self, state, reason=None, code=None, message=None):
        self.state, self.since, self.ended = state, self.cloud.now, (reason, code, message)

    def answer(self, what):
        if self.forgotten:
            raise NotFoundError(f"No Sandbox with ID {self.object_id} found")
        self.cloud.answer(what)

    def status(self):
        self.answer("status")
        reason, code, message = self.ended
        return types.SimpleNamespace(
            state_name=self.state,
            is_running=self.state in ("running", "terminating"),
            termination_reason_name=reason,
            exit_code=code,
            message=message,
            since=datetime.datetime.fromtimestamp(self.since, datetime.timezone.utc),
        )

    def terminate(self, wait=False):
        self.answer("terminate")
        if self.state != "terminated":
            code = None if self.state in ("created", "scheduled") else 130
            self.become("terminated", "user_terminated", code)
        elif wait and self.ended[0] == "timeout":
            raise SandboxTimeoutError

    def exec(self, program, *_):
        self.answer("exec")
        code = self.look
        if program == "sync":
            self.synced, code = self.synced + 1, self.unsaved.pop() if self.unsaved else 0
        return types.SimpleNamespace(stdout=Stream(text=self.cards), wait=lambda: code)

    def tunnels(self):
        self.answer("tunnels")
        ports = self.asked["encrypted_ports"]
        return {port: types.SimpleNamespace(url=f"https://{self.object_id}-{port}.example") for port in ports}


class Dict(dict):
    def hydrate(self):
        return self

    def put(self, key, value, skip_if_exists=False):
        self.cloud.answer("put")
        if not skip_if_exists:
            self[key] = value
        return self.setdefault(key, value) is value


class Volume:
    """Its files by path. A value that is None is a directory, and one that is a path is a link."""

    def __init__(self, cloud, version):
        self.cloud, self.version, self.files, self.object_id = cloud, version, {}, f"vo-{len(cloud.made)}"
        cloud.made.append(self)

    def hydrate(self):
        return self

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.cloud.uploads += 1
        self.cloud.answer("uploaded")

    def batch_upload(self):
        return self

    def put_file(self, path, name):
        self.files[name] = path.read_bytes()

    def with_mount_options(self, **options):
        return self, options

    def listdir(self, path, recursive=False):
        found = {name: data for name, data in self.files.items() if name.startswith(path)}
        if path != "/" and not found:
            raise NotFoundError(path)
        kinds = {type(None): "DIRECTORY", bytes: "FILE"}
        kind = {name: types.SimpleNamespace(name=kinds.get(type(data), "SYMLINK")) for name, data in found.items()}
        size = {name: len(data) if type(data) is bytes else 0 for name, data in found.items()}
        entry = types.SimpleNamespace
        return [entry(path=name[1:], type=kind[name], size=size[name]) for name in found if name != path or found[name]]

    def read_file(self, path):
        if path not in self.files:
            raise FileNotFoundError(path)
        return iter([self.files[path]])

    def read_file_into_fileobj(self, path, file):
        file.write(self.files["/" + path])


class Image:
    def __init__(self, name):
        self.name, self.program = name, "that of the image"

    def entrypoint(self, program):
        self.program = program
        return self

    def build(self, _):
        return self


class Cloud:
    """The module `modal`. `on` holds what happens, once, just before Modal does what is named."""

    def __init__(self):
        self.now, self.sandboxes, self.dicts, self.volumes, self.on = 1_000_000.0, [], {}, {}, {}
        self.exception = types.SimpleNamespace(**{e.__name__: e for e in Error.__subclasses__()}, Error=Error)
        self.Sandbox = types.SimpleNamespace(create=self.create, from_id=self.sandbox, from_name=self.named)
        self.Dict = types.SimpleNamespace(from_name=self.dict)
        objects = types.SimpleNamespace(delete=lambda name, allow_missing: self.volumes.pop(name, None))
        named = {"from_name": self.volume, "from_id": self.volume_of, "rename": self.rename, "objects": objects}
        self.Volume, self.uploads, self.made = types.SimpleNamespace(**named), 0, []
        self.App = types.SimpleNamespace(lookup=lambda name, **_: name)
        self.Image = types.SimpleNamespace(from_registry=Image)
        self.environment = "main"
        nothing = types.SimpleNamespace(block=lambda: "nothing else")
        self.OutboundRoute = types.SimpleNamespace(tls=lambda domains: domains, any=lambda: nothing)
        self.OutboundPolicy = lambda routes: routes

    def answer(self, what):
        self.on.pop(what, lambda: None)()

    def sleep(self, seconds):
        self.now += seconds
        self.answer("sleep")

    def create(self, *argv, **asked):
        self.answer("create")
        if len({volume.object_id for volume, _ in asked["volumes"].values()}) < len(asked["volumes"]):
            raise InvalidError("The same Volume cannot be mounted in multiple locations")
        if self.holding(asked.get("name")):
            raise AlreadyExistsError(asked["name"])
        made = Sandbox(self, argv, asked)
        self.answer("created")
        return made

    def holding(self, name):
        """The sandboxes that have a name. One that has ended has it no longer."""
        return [it for it in self.sandboxes if name and it.asked.get("name") == name and it.state != "terminated"]

    def named(self, app, name):
        self.answer("named")
        if app != "stack" or not self.holding(name):
            raise NotFoundError(name)
        return self.holding(name)[0]

    def sandbox(self, id):
        found = [sandbox for sandbox in self.sandboxes if sandbox.object_id == id]
        found[0].stdin = Stream(found[0])
        return found[0]

    def dict(self, name, **_):
        found = self.dicts.setdefault((self.environment, name), Dict())
        found.cloud, found.object_id = self, f"di-{self.environment}-{name}"
        return found

    def volume(self, name, create_if_missing=False, version=None):
        if name not in self.volumes and not create_if_missing:
            raise NotFoundError(name)
        return self.volumes.setdefault(name, Volume(self, version))

    def volume_of(self, id):
        return next(volume for volume in self.made if volume.object_id == id)

    def rename(self, old, new):
        self.answer("rename")
        self.volume(old)
        if new in self.volumes:
            raise AlreadyExistsError(new)
        self.volumes[new] = self.volumes.pop(old)
