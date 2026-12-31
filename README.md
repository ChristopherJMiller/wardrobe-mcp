# wardrobe-mcp

An [MCP](https://modelcontextprotocol.io) server that saves clothes to a
[Whering](https://whering.co.uk) account, so an assistant can add a batch of
pieces from a conversation instead of one hover at a time.

Its saves are those of Whering's own browser extension, *Whering: Save to
Wardrobe*: the same calls in the same order with the same bodies, an image and
the product page it came from (when there is one) saved to the wardrobe, a
wishlist folder or a moodboard. It runs them one item at a time, at a person's
pace. Whering removes the background and classifies each piece itself. The
image can be a URL, as with the extension, a file the user attached in
ChatGPT, or base64; the server uploads the bytes itself either way, so no image
needs public hosting. Two reads, the wardrobe list and a single piece, are the
calls Whering's web app makes, since the extension has none. One edit, a
piece's tags (what the Whering app shows as Tags), uses a call none of
Whering's clients publish, found by trying it. Whering's other fields cannot be
edited from here, so the server also keeps its own metadata for each piece (a name, category, brand, colours, materials, tags, garment
attributes such as collar or neckline, style tags, seasons, occasions, fit,
styling notes) and outfits made of pieces, and never sends them to Whering.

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
| `save_to_wardrobe` | Up to 10 items per call, each one image (`image_url`, `image_file` or `image_base64`) with an optional `shop_link`, `external_id` and `sha256`; `image_files`, `dry_run` and `force` | idempotent |
| `list_wishlist_folders` | The wishlist folders | read-only |
| `create_wishlist_folder` | A new folder | |
| `save_to_wishlist` | Up to 10 items into a folder, the same way; each needs its `shop_link` | idempotent |
| `list_moodboards` | The moodboards, with their ids | read-only |
| `create_moodboard` | A new moodboard | |
| `add_to_moodboard` | Up to 10 images onto a moodboard, as `items` like the above (no shop link), or `image_urls` as before | idempotent |
| `list_wardrobe` | One page (12 pieces) of the wardrobe, as Whering's web app lists it: `{page, sort, search}`. Each piece: `id`, `category`, `image`, `created_at`, `archived`, `brand`, `shop_link`, `colours`, Whering's own `tags`, `styles` and `fabrics`, `is_favorite`, `privacy`, `saved_by_us` (`external_id`, `saved_at`, `sha256`) when this server saved it, and `metadata` when it has some. Filters (`category`, `brand`, `colours`, `materials`, `tags`, `style_tags`, `seasons`, `occasions`: the metadata or Whering's own; `attributes`, `missing_attributes`, `fit`, `metadata_text`, `has_metadata`: the metadata) page through the matching pieces only, with `matched` | read-only |
| `get_wardrobe_piece` | One piece by `id` or by the `external_id` it was saved with: the list's fields, plus `size`, `season`, `worn_count`, `price`, `care_details`, `comments`, and the `outfits` it is in | read-only |
| `find_saved` | This server's own record of past saves, looked up by `external_id` or image `sha256` (up to 100 of each): destination, folder or moodboard, piece id, when. No Whering call | read-only |
| `get_wardrobe_taxonomy` | The values in use: Whering's filter options for the wardrobe (categories, colours, fabrics, tags...), this server's metadata values (attributes by key) each with how many pieces have it, and the suggested attribute keys | read-only |
| `set_piece_metadata` | Up to 50 pieces, by `piece_id` or `external_id`: `name`, `category`, `brand`, `colours`, `materials`, `tags`, `attributes` (key to value, such as `collar: button-down`), `style_tags`, `seasons`, `occasions`, `fit`, `notes`. Left-out fields are kept, or cleared with `replace`; attributes change key by key | idempotent; local |
| `create_outfit` | An outfit of 1 to 20 pieces, with an optional `name`, `occasions`, `seasons`, `notes`. The same pieces make the same outfit (`replace` updates it) | idempotent; local |
| `list_outfits` | The outfits, newest first, optionally only those with a `piece_id` or for an `occasion`. No Whering call | read-only; local |
| `delete_outfit` | Delete an outfit by id; its pieces stay | destructive; local |
| `update_wardrobe_items` | Up to 25 pieces, by `piece_id` or `external_id`, with Whering tags to add (`add_tags`, in Whering's form: `point collar` is sent as `point-collar`) and to remove (`remove_tags`), up to 20 each; `dry_run`. Changes the tags Whering and its app show, one piece about a second apart: each result is `updated`, `unchanged`, `would_update`, `failed` or `not_attempted`, with the tags before and after, `still_in_styles` and `new_to_this_wardrobe` | destructive; idempotent |

`delete_outfit` and `update_wardrobe_items` (which can remove tags) are the
destructive tools, and only `list_outfits` and `delete_outfit` are
closed-world. "Local" means the data is this server's own (see [Metadata and
outfits](#metadata-and-outfits)): `set_piece_metadata` and `create_outfit` only
read Whering, to check that the pieces exist. Apart from tags (see [Tag
edits](#tag-edits)), the server cannot edit or delete Whering's own fields or
pieces; do that in the Whering app. New wardrobe pieces are public by default, as they are from the
extension.

`saved_by_us` is how a collection kept elsewhere (say, a folder of audited
photos, each with an id like `WRD-0005`) is reconciled with the wardrobe: a
piece with it was saved from here, under that id and from that image; a piece
without it was added another way. `find_saved` answers the other direction,
whether an id or an image has been saved yet.

### Image sources

Each item gives its image exactly one way. An item with none, or with more than
one, is skipped with the reason; the rest of the batch goes on.

- `image_url`: fetched as the extension fetches it (below).
- `image_file`: one of the call's `image_files`, the files the user attached
  in ChatGPT, named by its index (from 0) or by its `file_name` or `file_id`
  (the schema says `"type": ["integer", "string", "null"]`). The three save
  tools declare `_meta["openai/fileParams"]: ["image_files"]`, so ChatGPT
  passes each attachment there as `{download_url, file_id, mime_type,
  file_name}`. The server downloads it with the same guards as an image URL:
  public addresses only, 15 MB, the same timeouts. `download_url` is signed,
  so it is never returned, recorded or logged; results name the file by its
  index, `file_id` and `file_name`.

  A name must match exactly one file. One that matches none, or several, is
  that item's error, and the reason lists the files there are (the first ten,
  by index and name). `image_file` is not a path: the server cannot read the
  assistant's sandbox, and ChatGPT has been seen passing `/mnt/data/x.png`. A
  value that looks like one (starting with `/`, `~`, `sandbox:` or `file:`,
  or holding `:\`) gets a reason that says so, and to attach the file or send
  it as base64. Any other value (a negative or decimal number, an object) is
  also that item's error with the same advice, not a failed call. Reasons
  quote a given value only when it is at most 100 characters and not an http
  URL.
- `image_base64`: the image itself, as plain base64 or a
  `data:image/<type>;base64,` URI. Whitespace, missing padding and the
  URL-safe alphabet are all fine. It is never returned, recorded or logged:
  results say `"source": "base64"`, with the image's type, width, height,
  bytes and sha256.

Attached and base64 images must be JPEG, PNG or WebP, judged from the bytes; a
data URI's or a file's stated type is ignored for what the bytes are, and
anything else is refused with the reason. The size rules are a URL image's: at
most 15 MB, over 200 px on the shorter side. URL images are checked as before.

Base64 is for small images and for scripts that call the server directly. In
a chat, an assistant cannot write out a photo of several megabytes as base64:
it would have to type the whole thing out as text, and a long one gets cut off
or garbled. Worse, a dropped or changed character can still decode to a
different image that looks valid. Photos the user attaches in ChatGPT go
through `image_files`, and nothing has to be typed out.

Every item also takes an optional `sha256`: the SHA-256 of the image's bytes,
64 hex characters in either case. The server hashes the bytes it decoded,
downloaded or fetched and compares. On a mismatch the item is skipped and
nothing is saved; the reason names both hashes (`the bytes received don't
match sha256: <given> given vs <received> received; a base64 copy was probably
altered; re-encode it or attach the file instead`), and the result's `image`
describes what was received, so a cut-off copy shows in its byte count. A
malformed value is that item's error too. The tool descriptions ask an
assistant that sends base64 to hash the file before encoding it and pass the
hash along. The ledger is unchanged: its `sha256` is the computed hash, as
before.

Every item also takes an optional `external_id`: your own id for it, 1 to 64
characters from `A-Z a-z 0-9 . _ : / -`, starting with a letter or digit. It is
recorded with the save, returned in the item's result, and is a duplicate key
(below).

`dry_run` works for every source: it fetches, downloads or decodes the image,
checks it (and its `sha256`, when given), reports what would happen and saves
nothing.

### The calls

Each save is the extension's single-item flow:

1. `GET` the image with the extension's `Accept` header. It must be an image,
   not SVG, at most 15 MB, and more than 200 px on its shorter side (the
   extension's own rule). An attached file is downloaded the same way, and
   base64 is decoded instead.
2. `POST /app/v1/bucket/image`, multipart, `resource_type` (`piece`,
   `wishlist` or `moodboard`) then `file` (named `blob`, with the image's
   type), which returns the stored `image_url`.
3. `POST /app/v1/piece {image_url, shop_link}`, or
   `POST /app/v1/wishlists/items {folders, url, image_url}`, or
   `PATCH /app/v1/moodboards/<id> {imagesToAdd}`. A wardrobe item with no shop
   link is sent as `{image_url}` alone, with no `shop_link` key; tried against
   the real API (2026-12-30), Whering answers 201 and stores `shop_link: null`.
   The extension always has one, so this is the one save that differs from it.

Requests carry `Authorization: Bearer <Firebase ID token>` and the extension's
JSON. They do not pretend to be a browser: there is no faked `Origin` or
User-Agent. Image and product-page fetches send
`User-Agent: wardrobe-mcp/<version> (+<this repo>)`. The extension's analytics
events are not sent.

### Reads from the web app

`list_wardrobe` and `get_wardrobe_piece` make the calls Whering's web app
(app.whering.co.uk) makes, exactly as it sends them:

- `GET /app/v1/piece?page=<n>&limit=12&userId=<uid>&sort=<sort>&onlyFavourite=false&detailed=true&generateMetadata=true`,
  then `&search=<text>` only when there is a search. The web app leaves out
  empty filters, and Whering refuses them ("colours should not be empty"). The
  sorts are `createdAt-desc` (the default), `createdAt-asc`, `wornCount-desc`,
  `wornCount-asc`, `costPerWear-desc` and `costPerWear-asc`.
- `GET /app/v1/piece/<id>?userId=<uid>`.

Every field of a piece is treated as optional, and timestamps (seconds or
milliseconds) are returned as ISO 8601. **The extension drift check does not
cover these two calls**: they are not the extension's, so they are not in its
fingerprint or `IMPLEMENTED_METHODS`. A change on Whering's side shows as failed
reads in `wardrobe_whering_responses_total{class="client"}`.

### Tag edits

`update_wardrobe_items` changes a piece's tags with
`PATCH /app/v1/piece/<id>?userId=<uid>` and the JSON body
`{"attributes": [<every tag the piece keeps>]}`. Neither the extension nor the
web app makes this call (the web app cannot edit a piece). It was found by
trying it on a throwaway piece, on 2026-12-30:

- Whering replaces `attributes`, the list its apps show as Tags, with the list
  sent, leaves every other field as it was, and answers the piece.
- It drops fields it does not take without an error: `styles` is one. Whering
  usually copies a piece's styles into its tags when it classifies it, so a
  removed style stays in `styles` (shown on each piece) and is reported as
  `still_in_styles`.
- It takes any tag sent, including one no piece in the wardrobe had
  (`point-collar`; `collar` was on one). Whering's own tags are lower case with
  dashes, and the server sends added ones that way. A tag that no piece in the wardrobe has
  yet is reported as `new_to_this_wardrobe`, as the app may show an unfamiliar
  one as written.

For each piece the server reads it (`GET piece/<id>`), works out the new list
(the removed tags taken out, compared as case, dashes and spaces alike; the
added ones it lacks put at the end), sends it only when it differs, and checks
that the answer holds it. Pieces go one at a time, at least a second apart
across calls, within 40 seconds a call; pieces left are `not_attempted`, and
sending the call again is safe. Each change is logged (piece id, tags added
and removed) and counted as
`wardrobe_items_total{destination="tags",status=...}`. Nothing watches this
call for drift: a change on Whering's side shows as failed edits.

### Metadata and outfits

Whering's web app cannot edit a piece, and its tags are the only field this
server changes (see [Tag edits](#tag-edits)), so what an assistant or an audit knows about a piece is kept here,
in `DATA_DIR/overlay.json`, beside the ledger. It is never sent to Whering, and
it stays out of the Whering app.

- **Metadata** is per piece id. List values (colours, materials, tags, style
  tags, seasons, occasions) are kept trimmed and in lower case, each once, up
  to 20 per list (40 tags) and 50 characters each; `name`, `category`, `brand`
  and `fit` up to 100 characters, `notes` up to 2000.
- **Attributes** are garment details by key, up to 30 per piece: keys in lower
  case with `_` for spaces and dashes (`Sleeve Length` is `sleeve_length`),
  values in lower case. A call changes only the keys it names; an empty value
  removes one. The keys to prefer, so pieces compare, are in the tool's schema
  and `get_wardrobe_taxonomy`: collar, neckline, sleeve_length, length,
  pattern, closure, pockets, hem, cuffs, rise, leg, waist, lining, texture,
  formality, warmth, layer. `missing_attributes: ["collar"]` (with `category`)
  lists what is left to describe.
- **Whering's own tags** (its `attributes`, such as `round-neck`), styles and
  fabrics are shown on each piece as `tags`, `styles` and `fabrics`. Filters on
  colours, materials, tags, style tags, seasons, occasions, category and brand
  match them as well as the metadata; dashes, underscores and spaces compare
  alike. A piece can be named by the `external_id` it was saved with, so a sync
  from a sheet of `WRD-` ids needs no piece ids. Each piece must be in the
  wardrobe: saved by this server, or found by `GET piece/<id>`. Metadata with
  every field empty is removed.
- **Filtering** by metadata reads the whole wardrobe from Whering (up to 50
  pages of 12, in the order asked), keeps it for 30 seconds or until the next
  wardrobe save or tag edit, and pages through the matches itself. Within a field any
  value matches; every field given must match.
- **Outfits** are named by their pieces: the id is `o-` and 12 hex characters
  of the SHA-256 of the sorted piece ids, so the same pieces always make the
  same outfit and a resent call makes no second one.
- **On disk**, the file is rewritten whole on each change (a temporary file,
  synced, then renamed over the old one). A damaged file stops startup instead
  of being replaced. Up to 5000 pieces with metadata and 1000 outfits.

### Safeguards

- **Pace and caps.** Items go one at a time, at least `SAVE_MIN_GAP_SECS`
  apart, with hourly and daily caps (creating a folder or moodboard counts).
  A call stops after `CALL_BUDGET_SECS`. Items not reached are returned as
  `not_attempted` with the reason and, at a cap, when it frees up. Sending
  the same batch again carries on.
- **Tag edits read first.** `update_wardrobe_items` checks every item before
  sending anything, reads each piece before changing it, sends a piece's tags
  only when they differ, and checks what Whering kept. Pieces go a second
  apart within 40 seconds a call, and `dry_run` sends nothing.
- **No repeats.** Every save is written to `DATA_DIR/ledger.jsonl` (appended
  and synced per entry; a damaged line stops startup instead of being
  skipped). An image saved before to the same place, matched by URL or by
  its bytes' sha256 (for every source), comes back `duplicate` unless
  `force`. So does an `external_id` already saved to the same place, whatever
  the image; it is checked before anything is fetched. `saved_before` says
  when, the piece id, and what matched. Failed saves are not counted, so they
  can be retried.
- **One failure doesn't stop a batch.** A broken link does: a refused token
  stops the rest of the batch, and `whering_status` says to link again.
- **Public internet only.** Image and page URLs, and attached files' download
  URLs, must be `http(s)` on default ports, without credentials. Every
  address they resolve to, and every redirect hop, must be public. Private,
  loopback, link-local, CGNAT and documentation ranges are refused. Run it
  behind an egress policy as well.
- **Images and signed URLs stay in.** Base64 data and download URLs are not in
  results, errors, the ledger, metrics labels or logs. A base64 or file save is
  recorded by its hash (and the file's name). serde's message for a mistyped
  argument quotes the value it could not read, so long quoted values are cut
  from those errors. Logs never go finer than `debug`, whatever `RUST_LOG`
  says: at `trace`, rmcp prints whole requests and responses, and the HTTP
  libraries what they send.
- **Bounded requests.** rmcp refuses an MCP request body over 4 MiB by
  default; base64 images need more, so the limit is `MAX_REQUEST_BYTES`
  (24 MiB by default, at most 64 MiB). The body is read only after the token
  is checked. A request is held while its base64 is decoded, one item at a
  time, and each item's text is freed once decoded.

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
| `DATA_DIR` | no | `/data` | Where the ledger and the metadata and outfits (`overlay.json`) live; keep it on a volume |
| `SAVE_MIN_GAP_SECS` | no | `5` | Least time between saves (2–600) |
| `SAVES_PER_HOUR` | no | `60` | Hourly cap (1–1000) |
| `SAVES_PER_DAY` | no | `150` | Daily cap (1–5000) |
| `CALL_BUDGET_SECS` | no | `45` | Longest one tool call works (15–600) |
| `MAX_REQUEST_BYTES` | no | `25165824` (24 MiB) | Largest MCP request body, in bytes (1048576–67108864, 1–64 MiB); base64 images ride in it |
| `BIND_ADDR` | no | `0.0.0.0:8080` | Listen address |
| `ALLOWED_HOSTS` | no | any | Comma-separated `Host` values to accept |
| `RUST_LOG` | no | `info` | Log filter; never finer than `debug` |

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
(`wardrobe_whering_responses_total{class="client"}`) instead. Nor does it see
the two web-app reads, which are not the extension's (above).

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

Tests run against an in-process fake Whering (its API, the web app's piece
reads and the Firebase endpoints), a fake shop (which also serves attached
files from signed URLs) and a fake OIDC issuer with locally generated keys.
Nothing talks to a real server. They check each request the way the extension
(or the web app) sends it: method, path, query order, JSON bodies byte for
byte, multipart part order, filename and type, and that no browser headers are
faked. The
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
