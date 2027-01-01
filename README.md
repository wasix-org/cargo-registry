# wasix-cargo-registry

An **overlay cargo registry** for WASIX. It hosts WASIX-specific forks of
public crates and transparently redirects every other request to crates.io,
so consumers get "forks where they exist, crates.io for the 99% case" from a
single registry URL — with no per-crate `[patch]` entries.

## How it works

Cargo has no native registry-fallback mechanism, so the overlay presents
itself as a single [sparse registry](https://doc.rust-lang.org/cargo/reference/registry-index.html#sparse-protocol)
and does the merging server-side:

- **Index requests** (`/xx/yy/crate-name`): if the crate has WASIX forks, the
  index file is served from storage; otherwise the request is answered with a
  `307` redirect to `https://index.crates.io/…`. Cargo follows redirects and
  forwards `If-None-Match`, so its client-side index caching keeps working.
- **Downloads** (`/api/v1/crates/{name}/{version}/download`): fork versions
  (recognizable by their `+wasix.N` suffix) are served from storage (or via a
  presigned S3 redirect); everything else redirects to
  `https://static.crates.io/…`.
- The server never contacts crates.io itself and caches nothing — fallback
  traffic flows directly between the client and crates.io's CDN.

Consumers wire it in with [source replacement](https://doc.rust-lang.org/cargo/reference/source-replacement.html),
committed to the project:

```toml
# .cargo/config.toml
[source.crates-io]
replace-with = "wasix"

[source.wasix]
registry = "sparse+https://cargo-registry.wasix.org/"
```

From then on, forks apply transitively (a fork's dependencies resolve through
the overlay too) and everything unpatched comes from crates.io.

## Versioning and yank policy

- Every fork is published as `<upstream-version>+wasix.N` (e.g.
  `1.24.2+wasix.1`); bump `N` for fork revisions.
- For a forked crate the index contains **only** fork builds, so the resolver
  can never silently pick an un-WASIX'd upstream release. Build metadata is
  ignored in semver matching, so `tokio = "1.24"` accepts `1.24.2+wasix.1`.
  A [shadow limit](#shadow-limits) relaxes this per crate for upstream
  versions known to support WASIX natively.
- On each publish, all but the highest `+wasix.N` build per upstream base
  version are marked yanked. New resolutions land on the newest build; old
  builds stay fetchable through existing lockfiles. The policy never
  *un*yanks: a manually yanked build stays yanked.

### Shadow limits

Full shadowing is wrong for a crate once upstream gains native WASIX support
at some version (e.g. ring from 0.17): every newer upstream release would
need a redundant fork build. A **shadow limit** caps the shadowing instead:
set it to the first upstream release that works on WASIX. Fork builds stay
authoritative below the limit, and upstream versions at or above it are
merged into the served index straight from the crates.io sparse index (an
upstream entry whose base version collides with a fork build is dropped —
the fork wins).

```console
$ wasix-cargo-registry shadow-limit set ring 0.17.0 \
    --registry-url https://…    # token via --token or REGISTRY_TOKEN
$ wasix-cargo-registry shadow-limit list --registry-url https://…
$ wasix-cargo-registry shadow-limit clear ring --registry-url https://…
```

Limits live in storage (`shadow-limits.json`) and are cached in process for
60 s; upstream index data is fetched lazily and cached per crate for one
hour, so new upstream releases appear within the hour and a limited crate
costs at most one upstream fetch per hour per instance. If the upstream
fetch fails, the server serves stale data when it has some and fork builds
only otherwise, retrying after 60 s — never an error. Downloads need no
changes: merged upstream versions carry no `+wasix` suffix, so they already
redirect to `static.crates.io`. The `/publish/` index ignores limits — it
stays forks-only so cargo's pre-publish duplicate check keeps working. This
is the one deliberate exception to "the server never talks to crates.io",
and it only applies to crates with a limit set.

### Publishing goes through the forks-only index

`cargo publish` refuses to publish a version that already exists on the
target index, and that check ignores build metadata. Through the overlay
root, the crates.io passthrough makes a live upstream `1.24.2` block the
first `1.24.2+wasix.1` — so publishers point cargo at `/publish/` instead, a
second sparse-index root that serves exactly the fork builds hosted here and
404s everything else (it shares `config.json` endpoints with the overlay, so
publish/yank land on the same API):

```console
$ CARGO_REGISTRIES_WASIX_INDEX="sparse+https://cargo-registry.wasix.org/publish/" \
  CARGO_REGISTRIES_WASIX_TOKEN="…" \
  cargo publish --registry wasix
```

Consumers must never use `/publish/` — resolution needs the overlay root.

### Publishing a new build of an existing base version

Through `/publish/`, cargo's duplicate check sees exactly the fork builds,
so a *live* `1.24.2+wasix.1` blocks `cargo publish` of `1.24.2+wasix.2`.
Yanked versions don't count, so the bump flow is:

```console
$ cargo yank tokio@1.24.2+wasix.1 --registry wasix
$ cargo publish --registry wasix
```

(The server would have yanked `+wasix.1` on publish anyway.)

## Running

```console
$ cargo run -- --base-url http://localhost:8000 --auth-token-hashes <sha256,...>
```

Every option is a CLI flag with an env-var equivalent (flags win). `--help`
shows the full list:

| Flag | Env | Default | Meaning |
|---|---|---|---|
| `--listen-addr` | `REGISTRY_LISTEN_ADDR` | `0.0.0.0:8000` | Bind address |
| `--base-url` | `REGISTRY_BASE_URL` | *(required)* | External base URL (used in `config.json`) |
| `--auth-token-hashes` | `REGISTRY_AUTH_TOKEN_HASHES` | *(unset)* | Comma-separated SHA-256 hashes of publish tokens. Unset = mutations disabled |
| `--crates-io-index-url` | `REGISTRY_CRATES_IO_INDEX` | `https://index.crates.io` | Upstream sparse index (passthrough + shadow-limit merges) |
| `--storage` | `REGISTRY_STORAGE` | `local` | `local` or `s3` |
| `--storage-path` | `REGISTRY_STORAGE_PATH` | `./data` | Root directory (local backend) |
| `--s3-endpoint` | `REGISTRY_S3_ENDPOINT` | — | S3 endpoint URL (required for s3) |
| `--s3-region` | `REGISTRY_S3_REGION` | — | S3 region (required for s3) |
| `--s3-bucket` | `REGISTRY_S3_BUCKET` | — | S3 bucket (required for s3) |
| `--s3-access-key-id` / `--s3-secret-access-key` | `REGISTRY_S3_ACCESS_KEY_ID` / `REGISTRY_S3_SECRET_ACCESS_KEY` | — | S3 credentials (required for s3) |

Invalid values — a plaintext token where a hash belongs, s3 storage without
credentials — fail at startup, not on first use.

## Tokens

There are no users and no registration: publishing is authorized by bearer
tokens whose **SHA-256 hashes** are the only thing the server ever stores.

```console
$ wasix-cargo-registry generate-token
token (for the publisher's CI secrets, e.g. CARGO_REGISTRIES_WASIX_TOKEN):
  wasix_0000…0000
sha-256 hash (for the server's REGISTRY_AUTH_TOKEN_HASHES, e.g. a Wasmer Edge app secret):
  ffff…ffff
```

- the **token** goes into a GitHub Actions secret in the fork repos,
  consumed as `CARGO_REGISTRIES_WASIX_TOKEN`;
- the **hash** goes into the `REGISTRY_AUTH_TOKEN_HASHES` app secret on
  Wasmer Edge (`sha256:`-prefixed values are also accepted).

Secrets are never put in `app.yaml` (which `wasmer deploy` rewrites anyway);
set them as Edge app secrets once:

```console
$ wasmer app secrets create REGISTRY_AUTH_TOKEN_HASHES <sha256[,sha256...]>
$ wasmer app secrets create REGISTRY_S3_ACCESS_KEY_ID <key id>    # s3 backend
$ wasmer app secrets create REGISTRY_S3_SECRET_ACCESS_KEY <secret> # s3 backend
```

A leaked server config therefore reveals nothing publishable. Reads never
require a token (`config.json` doesn't set `auth_required`), which also
keeps tokens off the redirect path to crates.io.

**Rotation** (zero downtime): `generate-token` again, append the new hash to
`REGISTRY_AUTH_TOKEN_HASHES`, redeploy, swap the GitHub secret to the new
token, remove the old hash, redeploy.

On Wasmer Edge, mount a volume and point `REGISTRY_STORAGE_PATH` at it, or
use the S3 backend (downloads then redirect to presigned URLs instead of
streaming through the server).

## Building for WASIX

The server dogfoods the registry itself: `.cargo/config.toml` (written by
`cargo wasix init` and committed) routes crates.io through the overlay, so
the WASIX forks of tokio, hyper, reqwest, and their transitive stacks
resolve as ordinary `+wasix.N` versions — no `[patch.crates-io]` entries and
no version pins. Native builds use the same forks; they only add WASIX
support.

Both storage backends work on WASIX, including S3 over HTTPS.

```console
$ cargo wasix build --release
$ wasmer run target/wasm32-wasmer-wasi/release/wasix-cargo-registry.wasm \
    --net --enable-threads \
    --mapdir /data:/path/to/registry-data \
    --env REGISTRY_LISTEN_ADDR=0.0.0.0:8000 \
    --env REGISTRY_BASE_URL=https://cargo-registry.wasix.org \
    --env REGISTRY_AUTH_TOKEN_HASHES=… \
    --env REGISTRY_STORAGE_PATH=/data
```

Publishing uses the standard cargo API, so fork repos just need the
`CARGO_REGISTRIES_WASIX_INDEX`/`CARGO_REGISTRIES_WASIX_TOKEN` env vars shown
above — with the index pointing at `/publish/`, not the overlay root.

## Operational notes

- A `Cargo.lock` produced through the overlay pins `+wasix` versions that
  only exist here; building without the overlay config fails fast with "no
  matching package". Commit the `.cargo/config.toml` and build consistently
  through the overlay.
- Cargo records the source of overlay-resolved crates as `crates-io` in
  lockfiles (that's how source replacement works); this is expected.
- `cargo publish` to crates.io from behind the overlay still works — cargo
  requires an explicit `--registry` when crates-io is replaced.

## Concurrency

Edge scales instances freely and can share one volume (NFS) or bucket across
all of them, so mutations are guarded by **cross-process, crate-scoped locks
held in the storage backend itself** (`locks/{crate}`):

- Acquisition uses the one primitive both backends provide atomically:
  create-if-absent (`O_EXCL` locally — a WASI `path_open` oflag, no file
  locking APIs involved; `PUT If-None-Match: *` on S3).
- Staleness is judged by the backend's own write timestamp (mtime /
  `Last-Modified`), and locks older than 60s are stolen, so a dead instance
  can't block a crate forever. Acquirers wait up to 10s, then return 503 for
  the publisher to retry.
- TTL stealing can't fully distinguish a dead holder from a stalled one, so
  holders re-verify ownership immediately before their final write, and on
  S3 the index write is additionally ETag-fenced (`If-Match`) — which closes
  that race completely there. The integration tests verify the S3 provider
  actually honors conditional writes; when pointing at a new provider, make
  sure the SeaweedFS test suite equivalent passes against it.

Reads never take locks.

## CDN caching

The Edge CDN cache is enabled in `app.yaml` (`capabilities.cdn_cache`) and
only stores responses with explicit `Cache-Control` headers, which the server
sets per route:

- **Downloads are immutable** (`public, max-age=31536000`): a published
  `name@version` never changes, and passthrough 307s to `static.crates.io`
  are version-addressed. This is the only bulk-bytes path, so it's where
  caching matters. S3-backend presigned redirects are the exception
  (`private, max-age=0`) — the signed URLs expire.
- **Index responses carry no cache headers and must stay that way** (on both
  index roots): index files change on every publish/yank, and a crate's
  passthrough redirect — or its `/publish/` 404 — becomes wrong the moment
  its first fork is published.
- Download 404s carry no headers either (a publish makes them valid), and
  `/` + `/config.json` cache for 5 minutes.

Each deploy starts a fresh cache namespace; `wasmer app cdn purge` clears it
manually (useful in the unlikely event an orphaned tarball was fetched and
cached before its publish was retried).

## Endpoints

| Endpoint | Behavior |
|---|---|
| `GET /health` | Storage-touching health probe; 503 when the backend is unreachable (never cached) |
| `GET /list` | Human-readable inventory: hosted crates, fork builds, shadow limits |
| `GET /config.json` | Sparse-registry config pointing `dl`/`api` at this server |
| `GET /{index path}` | Fork index file, or 307 to `index.crates.io` |
| `GET /publish/config.json` | Same config; index root for publishers |
| `GET /publish/{index path}` | Fork index file, or 404 (no passthrough — keeps cargo's duplicate check working) |
| `GET /api/v1/crates/{name}/{version}/download` | Fork tarball (or presigned S3 307), or 307 to `static.crates.io` |
| `PUT /api/v1/crates/new` | Standard cargo publish (token auth) |
| `DELETE /api/v1/crates/{name}/{version}/yank` | Yank (token auth) |
| `PUT /api/v1/crates/{name}/{version}/unyank` | Unyank (token auth) |
| `PUT /api/v1/crates/{name}/shadow-limit` | Set a shadow limit (token auth) |
| `DELETE /api/v1/crates/{name}/shadow-limit` | Clear a shadow limit (token auth) |
| `GET /api/v1/shadow-limits` | List all shadow limits |
