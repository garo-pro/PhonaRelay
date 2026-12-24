# PhonaRelay

PhonaRelay turns the computers you already own into one text-to-speech service. A small **server** accepts text over an authenticated HTTP API and hands every job to the fastest free **peer**: a background client running on a desktop, laptop or home server, speaking with [Piper](https://github.com/OHF-Voice/piper1-gpl) on the CPU or, on Windows, on any graphics card (DirectML).

The server holds the voices. Every peer downloads them by itself as soon as it is registered, and again whenever you add one, so nobody copies files around.

Text and speech are encrypted for exactly one peer and never written to disk on either side.

It is the counterpart of [VerbaRelay](https://github.com/garo-pro/VerbaRelay), which does the same for speech recognition. Both can run on the same machines.

* [How it works](#how-it-works)
* [Security](#security)
* [Server setup](#server-setup)
* [Voices](#voices)
* [Client setup](#client-setup)
* [API](#api)
* [Configuration reference](#configuration-reference)
* [Statistics and logs](#statistics-and-logs)
* [Updates](#updates)
* [Building from source](#building-from-source)
* [Releasing](#releasing)
* [Repository layout](#repository-layout)

## How it works

1. **Enrollment.** On its first start a client asks for the server address and the server's master password. It creates an X25519 key pair, sends the public key and receives a personal token. The master password is used only for this step; every device has its own token.
2. **Voices.** The client compares its voices with the server's, downloads what is missing (checked with SHA-256) and deletes what the server no longer has.
3. **Scoring.** The client measures how fast it speaks a fixed text with the server's benchmark voice, on the CPU and on the graphics card, and keeps the faster one. The speed, in multiples of real time, becomes its **speech score**. The score is refined with every real job (moving average).
4. **Dispatching.** For each request the server picks the free peer with the highest score that has the voice, asks it whether it is available ("offer") and sends the text right behind, encrypted for this peer, so that no time is lost waiting for the answer. A peer that declines drops the text unread. A peer works on one job at a time; while it is busy, the next best peer is asked.
5. **Results.** The peer sends the audio back while it is made, losslessly compressed: whole sentences, or with `stream` the first third of a second of a sentence as soon as it exists, so the caller can already listen. If a peer declines, gets stuck or disconnects, the job moves to the next peer.
6. **Long texts** (1500 characters or more by default) are cut between sentences and spoken in parallel on several idle peers, then put back together in order.

All native code runs in a separate worker process, so even a crashing graphics driver cannot take the client down; after repeated failures of the graphics card the client falls back to the CPU on its own.

Peers are ready before the first job: they load up to four voices when they connect and speak a few words with them to warm up. A voice consists of two networks. The first, which decides what to say how, is small and always runs on the CPU. The second turns that into sound and is computed in pieces side by side, on the CPU's cores or on the graphics card. The pieces overlap, so the result is the same as in one go. Meanwhile the first network already works on the next sentence. After a pause a graphics card needs a moment to get up to speed, so with voices that are easy for the CPU, the first sentences of a text are made there as well.

There is no CUDA package: Piper's voices are so small that a current CPU (about 45 to 60 times real time with a "medium" voice) keeps up with an RTX 4070, and the CUDA libraries would add 1.6 GB. The graphics card pays off for "high" voices, where DirectML is about as fast as CUDA.

## Security

| Layer | Protection |
|---|---|
| Transport | TLS 1.3/1.2 (rustls) between all parties. Plain HTTP only with explicit opt-in for testing. |
| Text | Per job: ephemeral X25519 key exchange with the selected peer, HKDF-SHA256, ChaCha20-Poly1305. Only the peer that was asked can decrypt it. |
| Speech | Encrypted the same way with a separate key from the peer back to the server. Job id, chunk number and end marker are authenticated, so chunks cannot be replayed, reordered or left out. |
| At rest | Text and speech are held in memory only and never written to disk. |
| Voices | Downloaded only with a peer token, over TLS, and checked against the SHA-256 the server names before use. |
| Peers | Personal tokens, stored on the server only as SHA-256 hashes. Tokens of peers that have not connected for 14 days are removed automatically. Peers can be revoked at any time. |
| API callers | Separate API tokens (hashed), optional expiry, per-token rate limits and a limit of concurrent jobs. |
| Master password | Can be stored as an Argon2id hash; enrollment attempts are rate-limited per address. |
| Updates | Every update is verified with a minisign 2 (SLH-DSA) signature before use. |
| Logs | Tokens are redacted; texts are never logged. |

Note: the server necessarily sees the texts it receives from API callers and the speech it returns. It keeps them in memory only as long as a job runs (an hour longer for [kept jobs](#jobs-that-outlive-the-connection)).

## Server setup

The server runs on Linux.

```sh
# 1. Install the binary (from a release archive or `cargo build --release -p phonarelay-server`)
sudo install -m 755 phonarelay-server /usr/local/bin/
sudo useradd --system --home /var/lib/phonarelay --shell /usr/sbin/nologin phonarelay

# 2. Configuration
sudo phonarelay-server --config /etc/phonarelay/server.toml init-config
sudo phonarelay-server hash-password      # put the output into master_password_hash
sudoedit /etc/phonarelay/server.toml      # TLS certificate, voices, limits
sudo phonarelay-server --config /etc/phonarelay/server.toml check-config

# 3. Service
sudo cp phonarelay-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now phonarelay-server

# 4. A token for whoever submits text
sudo -u phonarelay phonarelay-server --config /etc/phonarelay/server.toml tokens create my-app
```

TLS: either point `[tls]` at a certificate (for example from Let's Encrypt) or remove the section and run the server behind a reverse proxy that terminates TLS (Caddy, nginx). Behind a proxy, set `trust_forwarded_for = true` so rate limits see real client addresses, and make sure the proxy forwards WebSocket upgrades for `/api/v1/peers/connect`.

### Docker

The repository contains a `Dockerfile` for the server and an example `compose.yaml`. The configuration directory is mounted read-only at `/etc/phonarelay`, database and voices live in a volume at `/var/lib/phonarelay`.

```sh
cp config/server.example.toml config/server.toml
$EDITOR config/server.toml   # master password; TLS files in ./config or no [tls] behind a proxy
docker compose up -d
docker compose exec server phonarelay-server tokens create my-app
```

The container runs as uid 10001, so the files in `./config` must be readable by it. Logs go to stdout (`docker compose logs`) and to `/var/lib/phonarelay/logs`.

## Voices

The server starts with `en_US-lessac-medium`, which it downloads by itself. More come from the public [Piper collection](https://huggingface.co/rhasspy/piper-voices) ([listen to them](https://rhasspy.github.io/piper-samples/)):

```sh
phonarelay-server voices available de          # by language code, name or language
phonarelay-server voices add de_DE-thorsten-high
phonarelay-server voices list
phonarelay-server voices remove de_DE-thorsten-high
```

(With the service from above: `sudo -u phonarelay phonarelay-server --config /etc/phonarelay/server.toml voices ...`; with Docker: `docker compose exec server phonarelay-server voices ...`.)

Your own voices work too: copy `<name>.onnx` and `<name>.onnx.json` into the voice directory (`<data_dir>/voices` unless configured otherwise). No restart is needed; the server notices changes within ten seconds and tells every connected peer.

* `[voices] install` lists voices the server downloads whenever they are missing, `default` is the voice for requests that name none, and `[voices.aliases]` gives voices other names.
* A job for a new voice waits until a peer has downloaded it.
* Voices that need another phonemizer than espeak-ng (the Japanese, Chinese pinyin, Hebrew, Thai and Lithuanian ones, eight in all) are not supported and refused with a message.
* Every voice has its own license, named in the `MODEL_CARD` next to it. Some exclude commercial use.

## Client setup

### Windows

1. Extract `phonarelay-client-<version>-windows-x86_64.zip` into a folder you can write to, for example `%LOCALAPPDATA%\Programs\phonarelay`.
2. Start `phonarelay-client.exe`. The setup window asks for the server address, the master password and the device name. It then downloads the server's benchmark voice, measures the CPU and the graphics card and keeps the faster one, unless you choose one yourself.
3. From then on the client runs in the background and starts with Windows. Its tray icon shows whether it is connected or speaking. Clicking it, or pressing Enter or Space on it, opens the settings; its menu (right click or the context menu key) also checks for updates right away and exits the client. Starting the executable again also opens the settings window.

The windows use native controls with labelled fields and are fully usable with screen readers such as NVDA.

### Linux desktop

Same as Windows: extract the archive (for example to `~/.local/share/phonarelay-client`) and run `phonarelay-client`. The client registers itself in `~/.config/autostart`.

### Linux without a desktop

```sh
phonarelay-client setup                  # interactive, in the terminal
# or unattended:
PHONARELAY_MASTER_PASSWORD=... phonarelay-client setup \
    --server https://speech.example.com:8444 --name home-server

# run as a systemd user service (see packaging/systemd/phonarelay-client.service)
systemctl --user enable --now phonarelay-client
```

### Commands

| Command | Purpose |
|---|---|
| `phonarelay-client` | Run in the background (set up on first start; opens the settings if already running) |
| `phonarelay-client setup` | Set up this device again |
| `phonarelay-client settings` | Update interval, development builds and tones |
| `phonarelay-client status` | Status of the running client |
| `phonarelay-client reload` | Reload the configuration file |
| `phonarelay-client benchmark` | Measure the speech score |
| `phonarelay-client autostart enable/disable` | Start with the session or not |

Add `--headless` to any command to stay in the terminal.

## API

All calls need `Authorization: Bearer <api token>`.

### `POST /api/v1/speech`

JSON fields:

| Field | Default | Meaning |
|---|---|---|
| `text` | required | What to say. A blank line starts a new paragraph |
| `voice` | server default | A voice from `GET /api/v1/voices` |
| `speaker` | the first | Name or number of a speaker, for voices with several |
| `speed` | `1` | 0.25 to 4 |
| `sentence_silence_ms` | `200` | Pause between sentences |
| `noise_scale`, `noise_w_scale` | from the voice | Variation of the sound and of the rhythm, 0 to 2 |
| `format` | `wav` | `wav`, `mp3`, `opus` (in Ogg), `flac` or `pcm` (16-bit little-endian mono at the voice's sample rate) |
| `stream` | `false` | Send the audio while it is produced, from the first part of the first sentence on (FLAC arrives at the end) |
| `split` | `true` | Allow splitting long texts across peers |
| `peer` | any | Peer id or name, or a list of them, that must handle the request; needs `allow_peer_selection` |
| `peer_mode` | `require` | With `peer`: `require` fails the request if the peer cannot take it, `prefer` falls back to normal scoring |
| `exclude_peer` | none | Peer id or name, or a list of them, that must never handle the request |

```sh
curl -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
     -d '{"text": "Good morning.", "format": "mp3"}' -o morning.mp3 \
     https://speech.example.com:8444/api/v1/speech

# Listen while it is spoken
curl -sN -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
     -d '{"text": "...", "format": "mp3", "stream": true}' \
     https://speech.example.com:8444/api/v1/speech | ffplay -nodisp -autoexit -
```

The answer is the audio. Headers describe it: `X-PhonaRelay-Voice`, `X-PhonaRelay-Job`, `X-PhonaRelay-Duration-Ms` (not when streaming), `Server-Timing` and `X-PhonaRelay-Notice` for anything in the request that was not used. If a streamed job fails before its first audio, the answer is a normal error; afterwards the connection is cut.

**Lowest delay.** Send one sentence per request with `"stream": true` and `"format": "pcm"`. The body is then nothing but samples (16-bit little-endian mono), sent in chunks of any size, so a chunk may end in the middle of a sample. The rate is in the content type, for example `audio/pcm; rate=22050; channels=1`. A streamed `wav` starts with a header that names no length. Keep the connection open between requests.

**Timing.** `Server-Timing` says in milliseconds where the time of a request went: `queue` (until a peer was asked), `first-audio` (from then until its first audio arrived), `engine` (the peer's own work), `transfer` (the rest of the peer's time: network and encryption), `encode` (the audio format) and `total`. A streamed answer begins before the rest is known and only has `queue`, `first-audio` and `total`, the time until its first audio.

**Voice policy.** With `[voices] allow_request_override = false` a requested voice is ignored and a notice says so.

**Peer selection.** Ids and names come from `GET /api/v1/status`. With `[api] allow_peer_selection = true` a request can pin itself to a peer (`"peer": "my-desktop"`), prefer one (`"peer_mode": "prefer"`) or avoid one (`"exclude_peer": "shared-cpu"`). A required peer that is offline makes the job wait up to `queue_timeout_secs` and then fail with status 502; one that declines or fails the job makes it fail right away. Split texts obey the same restriction. The option defaults to `false`; then the fields are ignored with a notice.

Errors are JSON (`{"error": "..."}`) with status 400 or 422 (bad input), 401 (token), 413 (text too long), 429 (rate limit; see `Retry-After`), 502 (no peer could finish the job) or 503 (the server has no voice yet).

### `GET /api/v1/voices`

The server's voices with language, quality, sample rate and speakers, and which one is the default.

### Jobs that outlive the connection

Normally a job stops when the caller disconnects. Send a `PhonaRelay-Job-Id` header with a UUID of your choosing and the job is kept instead: the request is answered right away with status 202, the job runs to the end without anyone listening, and its audio stays available for an hour after it ends (`stream` has no effect). This is for phones, which may lock the screen or leave the app before a long text is done. Sending the same id again (a retried request) never starts a second job; another token can't use the id (409). When more than 1 GB of finished audio is waiting, the oldest is dropped early.

| Endpoint | Answer |
|---|---|
| `GET /api/v1/speech/{id}` | `{"id": ..., "status": "queued" \| "running" \| "done" \| "failed"}`, plus `speech` (duration, voice, size) when done or `error` when failed. 404 for an unknown id |
| `GET /api/v1/speech/{id}/audio` | The audio in the requested format; 409 while it is not done |
| `GET /api/v1/speech/{id}/events` | Progress as Server-Sent Events from the beginning, then live: `queued`, `notice`, `assigned` (which peer took which part), `part_done`, and finally `done` or `error` |
| `DELETE /api/v1/speech/{id}` | Stops the job (204), since disconnecting doesn't. A job that has already ended answers 200 with its state |

With `?wait=true` the first two answer once the job has ended. They also wait for a job whose request hasn't arrived yet, at most an hour, so a phone can start both at the same time. While waiting, `GET /api/v1/speech/{id}` sends a space every 15 seconds (white space before JSON is allowed) to keep the connection open.

### OpenAI compatible endpoints

With `[openai] enabled = true` (the default) the server also speaks OpenAI's speech API, so OpenAI SDKs and tools that let you set a base URL can use it directly. Set `[openai] enabled = false` to turn these routes off; they then answer 404.

| Endpoint | Notes |
|---|---|
| `POST /v1/audio/speech` | `input`, `voice`, `response_format` (`mp3`, `opus`, `flac`, `wav`, `pcm` at 24 kHz; not `aac`), `speed`, `stream_format` (`audio`, `sse`) |
| `GET /v1/models` | OpenAI's model names; all of them mean Piper |
| `GET /v1/audio/voices` | The server's voices, for tools that ask for them |

They use the same API tokens, rate limits, voice policy and peers as `/api/v1`. OpenAI's voice names (`alloy`, `nova`, ...) mean the server's default voice unless `[voices.aliases]` maps them; any other name must be one of the server's voices. `instructions` is accepted and ignored. Errors use OpenAI's shape (`{"error": {"message": ..., "type": ..., "code": ...}}`).

```python
from openai import OpenAI

client = OpenAI(base_url="https://speech.example.com:8444/v1", api_key=TOKEN)
with client.audio.speech.with_streaming_response.create(
    model="tts-1", voice="de_DE-thorsten-high", input="Guten Morgen."
) as response:
    response.stream_to_file("morning.mp3")
```

### `GET /api/v1/status`

Connected peers with backend, score, voices and state, plus the voice policy.

### `GET /api/v1/health`

Unauthenticated liveness probe.

## Configuration reference

* Server: [`config/server.example.toml`](config/server.example.toml), every option commented.
* Client: [`config/client.example.toml`](config/client.example.toml). The only user settings are the update interval, whether to install development builds, and the notification tones (on or off, and separately for speech jobs); everything else is written by the setup.

## Statistics and logs

```sh
phonarelay-server stats --days 7        # add --json for machine-readable output
phonarelay-server peers list
phonarelay-server peers revoke <id>
phonarelay-server tokens list
```

Statistics include jobs, failures, rejected voice overrides, minutes of speech and characters (total and per job), waiting time for a free peer, offer response times, processing times, time to the first audio, speed relative to real time, and per peer: device, score, online time in percent, finished and failed parts.

Logs are rotated daily: the server writes to `<data_dir>/logs` (or `[logging] dir`) and to stdout, in text or JSON. Clients log to `%LOCALAPPDATA%\phonarelay\data\logs` on Windows and `~/.local/share/phonarelay/logs` on Linux.

## Updates

The client updates itself without any user interaction: it checks GitHub releases on the configured interval, downloads in the background without a progress bar, verifies the minisign 2 signature, waits until no job is running, swaps the files and restarts. Stable builds follow version tags; with "development builds" enabled the client follows the rolling `dev` release instead. The native engine is only downloaded when it changed.

## Building from source

Requirements: Rust (stable), CMake 3.28+, a C/C++ compiler. The engine build downloads Piper, espeak-ng and onnxruntime at pinned versions. On Linux the GUI needs `libgtk-3-dev`.

```sh
# Native engine (Piper)
cmake -S engine -B build/engine -DCMAKE_BUILD_TYPE=Release
cmake --build build/engine --config Release --parallel
cmake --install build/engine --config Release --prefix dist/engine

# Rust
cargo build --release -p phonarelay-server
cargo build --release -p phonarelay-client                       # with setup and settings windows
cargo build --release -p phonarelay-client --no-default-features # terminal only

# The client loads the engine from its own directory:
cp -r dist/engine/lib/* target/release/                     # Linux
Copy-Item -Recurse dist\engine\bin\* target\release\        # Windows (PowerShell)
```

Tests: `cargo test --workspace --no-default-features`.

Local builds have automatic updates disabled; they are enabled by setting `PHONARELAY_UPDATE_REPO` and `PHONARELAY_UPDATE_PUBKEY` at build time, as the release workflow does.

## Releasing

1. Create a [minisign 2](https://github.com/jedisct1/minisign) key pair (post-quantum SLH-DSA): `minisign -G -s minisign2.key -p minisign2.pub`.
2. Repository secret `MINISIGN2_SECRET_KEY`: contents of `minisign2.key`. Repository secret `MINISIGN2_PASSWORD`: its password (omit for a key created with `-W`). Repository variable `MINISIGN2_PUBLIC_KEY`: the second line of `minisign2.pub`.
   The older Ed25519 settings (`MINISIGN_SECRET_KEY`, `MINISIGN_PASSWORD`, `MINISIGN_PUBLIC_KEY`) are optional: while the secret is set, assets are signed with both keys, so clients built with the Ed25519 key can still update to a build with the new key.
3. Bump `version` in `Cargo.toml`, then tag: `git tag v0.2.0 && git push --tags`.

Every push to `main` publishes a development build. Releases do not wait for macOS, because GitHub is often short of machines for it: the macOS client is added to the release once it is built, and `retry-release.yml` starts that job again when it never got a machine. Until then, clients on a Mac stay on the version they have. Release assets:

| Asset | Contents |
|---|---|
| `phonarelay-client-<v>-windows-x86_64.zip` | Client and engine (CPU and DirectML) |
| `phonarelay-client-<v>-linux-x86_64.zip`, `...-linux-aarch64.zip` | Client and engine (CPU) |
| `phonarelay-client-<v>-macos-arm64.zip` | Client and engine (CPU) for Apple Silicon |
| `phonarelay-app-<v>-<platform>.zip`, `phonarelay-manifest-<v>-<platform>.json` | Client without the engine, and file hashes, for the updater |
| `phonarelay-server-<v>-linux-x86_64.tar.gz` | Server, example configuration, systemd unit |
| `*.minisig2` | minisign 2 (SLH-DSA) signatures |
| `*.minisig` | Ed25519 signatures, while the legacy key is configured |

## Repository layout

```
crates/protocol   messages, per-job encryption, audio frames, voices
crates/server     API, peer WebSocket, scheduler, voice library, audio encoders, SQLite, statistics, admin commands
crates/client     background agent, worker process, setup and settings windows, updater
engine/           C ABI over Piper, built with espeak-ng and onnxruntime
config/           commented example configurations
packaging/        systemd units
scripts/          release packaging
.github/          CI and release workflows
Dockerfile        server container image (compose.yaml: example deployment)
```

## License

The source code is MIT, see [LICENSE](LICENSE). The client packages contain Piper and espeak-ng and are therefore distributed as a whole under the **GPL-3.0**. Details and all third-party components: [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
