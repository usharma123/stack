# Publishing bundles to OCI registries

Publish a directory containing `bundle.toml` and its supporting files:

```sh
stack publish ./my-bundle oci:ghcr.io/my-org/my-bundle:1.0.0
```

Use your own registry and repository in place of the example. Stack refuses to move an existing tag to different content unless you pass `--force`.

Consume the published bundle in `stack.toml`:

```toml
[[use]]
bundle = "oci:ghcr.io/my-org/my-bundle:1.0.0"
```

Run `stack compile` to resolve and lock it.

Stack checks the [names in a bundle](bundles.md#names-in-a-bundle) on publish and on load.
When pulling a layer, Stack also checks each file and directory path before unpacking that
entry. The path relative to the bundle root may use at most 4096 UTF-8 bytes, including one
`/` between components. Leading, repeated and trailing slashes and `.` components add nothing
to the count. A `..` component is always refused.

An overlong path fails with `bundle_invalid`. Shorten it and publish the bundle again.
`stack publish` does not enforce this path limit. The filesystem may impose smaller limits
on an individual name or on the full path including the cache directory.

## Authentication and transport

Registry credentials are `STACK_OCI_USERNAME` / `STACK_OCI_PASSWORD`, bound to exactly one
registry origin with `STACK_OCI_REGISTRY`:

```sh
export STACK_OCI_REGISTRY=https://ghcr.io
export STACK_OCI_USERNAME=my-user
export STACK_OCI_PASSWORD="$GHCR_TOKEN"
```

The origin is a scheme, host and port, with nothing after them: `https://ghcr.io` and
`https://ghcr.io:443` are the same origin, while `http://ghcr.io`, `https://ghcr.io:8443`,
`ghcr.io` and `https://ghcr.io/v2` are not accepted as it. The scheme is the one Stack uses for the
reference: HTTPS, or HTTP for loopback registries such as `http://localhost:5000` (`localhost` and
`127.0.0.1` are different origins).

- Credentials are offered only when that exact origin challenges a request for a reference that
  names it. A bundle reference, redirect, upload location or authentication challenge cannot
  move them anywhere else: every other registry is reached anonymously, so public registries
  keep working beside private ones.
- A registry that requires credentials Stack will not send it fails with `oci_unauthorized`.
- Credentials set without `STACK_OCI_REGISTRY`, with a value that is not an origin, or with only
  one of username and password fail closed with `oci_credentials_unbound` when a registry asks
  for authentication; nothing is sent.

A Bearer challenge names a token service (its realm). Stack asks only a token service on the
registry's own origin or one approved in `STACK_OCI_AUTH_REALMS`, a comma-separated list of
origins such as `https://auth.docker.io`, normalized the same way; an entry that is not an origin
is an error. The approved service receives the credentials only when the bound registry sent the
challenge; for any other registry it is asked anonymously. Token requests never follow
redirects. Stack accepts a token only from a 200 response and uses it only at the registry
that was challenged.

HTTPS cannot redirect authentication to HTTP. Plain HTTP is used only for loopback registries,
or elsewhere with exactly `STACK_OCI_PLAIN_HTTP=1`.

A token service that fails is named by its origin alone: the realm's path and query, which come
from the registry's challenge, and the service's reply are never echoed in errors.

Stack reads a manifest or blob only from a 200 reply: it never asks for part of one, so any
other success to a read (such as 202, 204 or 206) fails with `oci_failed` naming the status,
reported like the errors below. When publishing, only a 200 to the check for an existing blob
skips uploading it; after any other final status, success or not, Stack attempts the upload.
Uploads and manifest pushes accept any 2xx.

Other registry errors name Stack's own requests by scheme, host and path, without query or
fragment. A location the registry chose (an upload session, or wherever a redirect led) is named
by its origin alone, since its path or query may be a signed capability. When the failed request
carried credentials, went to an upload location, or followed any redirect, the error shows only
the HTTP status and up to four of the error codes the OCI Distribution Specification defines
(such as `DENIED` or `NAME_UNKNOWN`) that the reply lists, because the reply could echo the token,
signed URL or capability path; any other code is dropped. Otherwise it previews the reply with
control characters escaped, in at most 200 characters counted after escaping and ending in `...`
when cut, like other untrusted text in errors; an empty reply shows the status alone. Either
way Stack decodes at most 1 KiB of the reply and hands at most 16 KiB more of the connection's
bytes to the decoder than arrived with its headers, compressed or not.

Stack installs no logger for the HTTP library it uses. A program that embeds Stack and installs a
`log` logger must keep the `ureq` and `ureq_proto` targets below trace level: at trace they can
log unredacted HTTP traffic, including request paths and queries, redirect locations and request
headers such as `Authorization`.

Errors about a bundle layer show at most 200 characters of an entry name or archive error,
counted after escaping control characters, ending in `...` when cut. The same holds for a path
inside a pulled bundle when it is later hashed, checked for `.git` or `.stack`, or named by
`paths.bin` (an error naming two such paths shows at most 200 characters of both together), and
for an invalid manifest name or an unsupported tool option a bundle sets. The message about any
other refused tool or service of a bundle has control characters escaped and, past 400
characters, its middle replaced by `...`. The text output cuts long values in the details the same
way, and `--json` gives them in full.

When `bundle.toml` fails to parse, Stack quotes at most 100 characters of the line after
escaping control characters. The caret points at the reported line and column. If the parser's
message is cut, Stack keeps what the field expected (such as `expected a sequence`) and
shortens the value it echoes.

## References, digests and the cache

A reference's repository and tag must follow the registry grammar (lowercase repository parts
separated by `.`, `_`, `__` or `-`; tags of letters, digits, `_`, `.` and `-`, at most 128), and
its registry is a host and optional port, so nothing in it adds a path, query, fragment or
userinfo to a request (`source_invalid` otherwise). Every digest, whether a reference's
(`@sha256:...`), the one `stack.lock` records (`lock_invalid` otherwise), or the layer a manifest
names (`bundle_invalid` otherwise, before the layer is requested), must be `sha256:` followed by
64 lowercase hex digits before it names a cache directory or a registry request.

Pulled bundles are kept in Stack's cache by manifest digest and shared by every project. A
cached bundle is reused only with evidence that it is what that manifest holds:

- `stack.lock` pinning that digest with that content hash (checked without the registry, so
  locked projects work offline);
- or, for a reference not yet locked (or `compile --update`), the record Stack keeps beside each
  bundle it installs (`.oci-<digest>.evidence.json`: the manifest and layer digests, verified when
  the layer was downloaded, and the content hash of what it expanded to), as long as the cached
  tree still has that content hash.

Without either (a cache an earlier Stack filled, or one restored from elsewhere), Stack fetches
the manifest and layer again, verifies them, and reuses the cached tree only if it is the
layer's, recording the evidence so later uses need no registry. A cached tree that no longer
matches is `content_hash_mismatch` and is left in place for you to delete, since other projects
may be using it. A cached tree holding `.git` or `.stack` under any spelling (see
[bundles](bundles.md)) is `bundle_invalid`: delete it and retry. The evidence guards against a
cache Stack did not fill that way, not against another process running as you, which can change
the cache, its evidence or a project's `stack.lock` alike.

[All docs](../README.md)
