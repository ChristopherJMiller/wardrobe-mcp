# wardrobe-mcp

An [MCP](https://modelcontextprotocol.io) server that saves clothes to a
[Whering](https://whering.co.uk) account, so an assistant can add a batch of
pieces from a conversation instead of one hover at a time.

It does nothing Whering's own browser extension, *Whering: Save to Wardrobe*,
doesn't. It makes the same calls in the same order with the same bodies: an
image and the product page it came from, saved to the wardrobe, a wishlist
folder or a moodboard. It runs them one item at a time, at a person's pace.
Whering removes the background and classifies each piece itself.

**This is not a public API.** It is the private API the extension uses, read
from the extension's own code. Whering can change it at any time, and its
terms may not allow automated use. A weekly job (below) notices when the
extension changes. You use this at your own risk; it is not affiliated with or
endorsed by Whering.

It speaks the streamable HTTP transport at `/mcp`, and every request needs an
OpenID Connect bearer token from an issuer you choose. There is no way to turn
the token check off. It serves one Whering account.

## Tools

| Tool | What it does | Annotations |
|------|--------------|-------------|
| `whering_status` | Whether the link works, the account's first name, saves used against the caps | read-only |
| `find_product_images` | For a product page URL: candidate images (`og:image`, JSON-LD `Product.image`, large `<img>`s) and the shop link. Many retailers refuse server fetches; the result says so (`blocked`), and the assistant can pass image URLs it found itself | read-only |
| `save_to_wardrobe` | Up to 10 `{image_url, shop_link}` per call, with `dry_run` and `force` | idempotent |
| `list_wishlist_folders` | The wishlist folders | read-only |
| `create_wishlist_folder` | A new folder | |
| `save_to_wishlist` | Up to 10 items into a folder | idempotent |
| `list_moodboards` | The moodboards, with their ids | read-only |
| `create_moodboard` | A new moodboard | |
| `add_to_moodboard` | Up to 10 image URLs onto a moodboard | idempotent |

None is destructive, and all are open-world. Like the extension, the server
cannot list, edit or delete wardrobe pieces; do that in the Whering app. New
wardrobe pieces are public by default, as they are from the extension.

### The calls

Each save is the extension's single-item flow:

1. `GET` the image with the extension's `Accept` header. It must be an image,
   not SVG, at most 15 MB, and more than 200 px on its shorter side (the
   extension's own rule).
2. `POST /app/v1/bucket/image`, multipart, `resource_type` (`piece`,
   `wishlist` or `moodboard`) then `file` (named `blob`, with the image's
   type), which returns the stored `image_url`.
3. `POST /app/v1/piece {image_url, shop_link}`, or
   `POST /app/v1/wishlists/items {folders, url, image_url}`, or
   `PATCH /app/v1/moodboards/<id> {imagesToAdd}`.

Requests carry `Authorization: Bearer <Firebase ID token>` and the extension's
JSON. They do not pretend to be a browser: there is no faked `Origin` or
User-Agent. Image and product-page fetches send
`User-Agent: wardrobe-mcp/<version> (+<this repo>)`. The extension's analytics
events are not sent.

### Safeguards

- **Pace and caps.** Items go one at a time, at least `SAVE_MIN_GAP_SECS`
  apart, with hourly and daily caps (creating a folder or moodboard counts).
  A call stops after `CALL_BUDGET_SECS`. Items not reached are returned as
  `not_attempted` with the reason and, at a cap, when it frees up. Sending
  the same batch again carries on.
- **No repeats.** Every save is written to `DATA_DIR/ledger.jsonl` (appended
  and synced per entry; a damaged line stops startup instead of being
  skipped). An image saved before to the same place, matched by URL or by
  its bytes' sha256, comes back `duplicate` unless `force`. Failed saves are
  not counted, so they can be retried.
- **One failure doesn't stop a batch.** A broken link does: a refused token
  stops the rest of the batch, and `whering_status` says to link again.
- **Public internet only.** Image and page URLs must be `http(s)` on default
  ports, without credentials. Every address they resolve to, and every
  redirect hop, must be public. Private, loopback, link-local, CGNAT and
  documentation ranges are refused. Run it behind an egress policy as well.

## Linking an account

The extension signs in by handing off from Whering's web app. `link` does the
same, once, on your own machine:

```sh
wardrobe-mcp link --out ./whering-refresh-token
```

It prints the extension's login URL. Open it in a browser profile **without**
the extension installed, and sign in as usual. The browser then stops on a
blocked `chrome-extension://…/index.html?authCode=…` page. Paste that URL
into `link`; it is read from stdin, so the code stays out of your shell
history. `link` exchanges the code as the extension does and checks the
account. It writes only the Firebase refresh token, mode 0600. No password
passes through it.

Give that file to the server as `WHERING_REFRESH_TOKEN_FILE`. The server
mints hour-long ID tokens from it as Firebase's SDK does. To unlink, sign out
of Whering everywhere (or change the password), or remove the file.

## Authentication

Each request to `/mcp` needs `Authorization: Bearer <JWT>`. The token must:

- be signed by a key from the issuer's JWKS (found through
  `OIDC_ISSUER/.well-known/openid-configuration`), with an asymmetric
  algorithm;
- carry `iss` equal to `OIDC_ISSUER`, and an unexpired `exp`;
- be for `EXPECTED_CLIENT_ID`: a single `aud` must equal it; with several
  audiences, `azp` must equal it and `aud` must include it;
- carry an `email` listed in `ALLOWED_EMAILS_FILE` (one per line,
  case-insensitive, `#` comments), and not `email_verified: false`. The list
  fails closed.

Anything else gets `401`. `/healthz` and `/metrics` (Prometheus text) need no
token.

## Configuration

| Variable | Required | Default | Meaning |
|----------|----------|---------|---------|
| `OIDC_ISSUER` | yes | | Token issuer URL |
| `EXPECTED_CLIENT_ID` | yes | | OAuth client the tokens must be for |
| `ALLOWED_EMAILS_FILE` | yes | | Allowed e-mail addresses (re-read when it changes) |
| `WHERING_REFRESH_TOKEN_FILE` | yes | | The file `link` wrote |
| `DATA_DIR` | no | `/data` | Where the ledger lives; keep it on a volume |
| `SAVE_MIN_GAP_SECS` | no | `5` | Least time between saves (2–600) |
| `SAVES_PER_HOUR` | no | `60` | Hourly cap (1–1000) |
| `SAVES_PER_DAY` | no | `150` | Daily cap (1–5000) |
| `CALL_BUDGET_SECS` | no | `45` | Longest one tool call works (15–600) |
| `BIND_ADDR` | no | `0.0.0.0:8080` | Listen address |
| `ALLOWED_HOSTS` | no | any | Comma-separated `Host` values to accept |
| `RUST_LOG` | no | `info` | Log filter |

Metrics: `wardrobe_whering_responses_total{class}` (`ok`, `auth`, `client`,
`server`, `transport`), `wardrobe_items_total{destination,status}`, and
`wardrobe_link_ok` (whether the latest token refresh worked: a Whering 401 drops the cached token, and the next call refreshes it).

## Staying matched to the extension

`extension/fingerprint.json` pins what this server implements, as read from
the extension version it names (built into the binary; `whering_status`
reports it). It records the API base, the Firebase config, the image `Accept`
header, the 200 px rule and the list page size, and, **per method** of the
extension's API client:

- the string and template literals and the object keys in the method;
- the same from any module-level function it calls by bare name. The JSON
  helper that sets `Content-Type: application/json` and the body is reached
  this way (`...$t(e)`), so a change to how bodies are encoded shows up on
  each method that uses it;
- the field names of the object literals each method is called with.

```sh
wardrobe-mcp fingerprint --crx extension.crx       # or --dir an unpacked copy
wardrobe-mcp extension-check --pin extension/fingerprint.json --crx extension.crx
wardrobe-mcp unpack --crx extension.crx --out ./ext   # to read it as text
```

The extension's JavaScript is read as text with a small tokenizer; none of it
is run. `extension-check` sorts a difference by whether it reaches the calls
this server makes: the literal values, and the methods in
`IMPLEMENTED_METHODS` (`src/extension.rs`) with their call sites.

| Exit | Meaning | What the weekly `extension-drift` workflow does |
|------|---------|--------------------------------------------------|
| 0 | Identical | Nothing |
| 3 | Differs only outside our calls: the version, a method we don't mirror, a new method | Regenerates the pin, runs the test suite (which spells out every implemented method's print exactly, so it passes only if our calls are untouched), commits the pin to `main`, and starts the image build |
| 1 | Changes a call we make | Opens (or comments on) the `extension-drift` issue with the diff and assigns Copilot to draft a fix. The run fails. **Never auto-merged**: the tests use a fake Whering, so a person merges after one real save |
| 2 | Cannot read the extension (say, the client class moved) | Handled like 1 |

Copilot works from `.github/copilot-instructions.md`, and
`.github/workflows/copilot-setup-steps.yml` gives it a warm build and the
current extension unpacked in `/tmp/whering-extension`. To assign Copilot, the
workflow needs a fine-grained token in the `COPILOT_ASSIGN_TOKEN` secret
(the job's own token cannot assign it): this repository only, with read and
write on actions, contents, issues and pull requests. Without the secret the
issue is opened unassigned. Leave Copilot's "Require approval for workflow
runs" on; its pull requests are reviewed anyway.

What the fingerprint cannot see: module-level code the client reaches other
than by a bare function call (a value read from a shared object, a wrapper
around `fetch` outside the class), and code that builds a string at run time.
A change there passes as identical, and would show up as failed saves
(`wardrobe_whering_responses_total{class="client"}`) instead.

(GitHub pauses scheduled workflows in a repository with no activity for 60
days; re-enable `extension-drift` from the Actions tab.)

## Running

```sh
docker build -t wardrobe-mcp .
docker run -p 8080:8080 \
  -e OIDC_ISSUER=https://id.example.com -e EXPECTED_CLIENT_ID=wardrobe \
  -e ALLOWED_EMAILS_FILE=/run/secrets/emails \
  -e WHERING_REFRESH_TOKEN_FILE=/run/secrets/whering-refresh-token \
  -v ./secrets:/run/secrets:ro -v wardrobe-data:/data wardrobe-mcp
```

or `nix run .` with the same environment. Run one replica: the pace, caps and
ledger are per process.

## Development

```sh
nix develop          # Rust toolchain from rust-toolchain.toml
cargo test
cargo clippy --all-targets -- -D warnings
```

Tests run against an in-process fake Whering (its API and the Firebase
endpoints), a fake shop and a fake OIDC issuer with locally generated keys.
Nothing talks to a real server. They check each request the way the extension
sends it: method, path, query order, JSON bodies byte for byte, multipart part
order, filename and type, and that no browser headers are faked. The
fingerprint tests use a synthetic extension in `tests/fixtures/`. One more
checks the pin against a real copy when you have one:

```sh
WHERING_EXTENSION_CRX=extension.crx cargo test --test fingerprint
```

CI (`.github/workflows/image.yml`) runs fmt, clippy and the tests natively, with
the cargo cache from `Swatinem/rust-cache`. It then builds the image with
BuildKit's GitHub Actions cache. The Dockerfile compiles the dependencies in
their own layer, against stub sources, so a change to `src/` rebuilds only this
crate. On `main` it pushes `ghcr.io/<owner>/wardrobe-mcp:sha-<commit>` and puts
the digest in the run summary. Deployments pin that digest by hand.

## License

Apache-2.0
