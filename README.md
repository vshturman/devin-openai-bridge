# devin-openai-bridge

Unofficial local adapter exposing Devin Local models through the OpenAI Chat
Completions API. Rust port of the protocol used by
[pi-devin](https://github.com/mizorewww/pi-devin): the local **Devin CLI** owns login
and the model catalog, the bridge only translates requests.

Experimental, not affiliated with Cognition. It uses a private protocol that can
change without notice; check that your use complies with the provider's terms.

## Requirements

- A signed-in [Devin CLI](https://docs.devin.ai/cli) (`devin auth status`).
- Rust stable to build: `cargo build --release --locked` (binary: `target/release/devin-openai-bridge`).

The CLI is found via `$DEVIN_CLI`, `~/.local/bin/devin`, `~/.devin/bin/devin`, Homebrew,
`/usr/local/bin`, Devin.app's bundled binary, then `PATH`. Credentials are read from
`~/.local/share/devin/credentials.toml` on every request, so re-running
`devin auth login` needs no restart. The client version sent upstream is `devin version`
(override with `DEVIN_CLIENT_VERSION`). The account's `user-<hash>` id is fetched once via
`GetUserStatus` and sent as `<user id>:<session slug>`, like the current CLI; if that call fails,
the bare slug is sent.

## Run

```sh
devin-openai-bridge [--addr 127.0.0.1:8787]      # or DEVIN_BRIDGE_ADDR
export DEVIN_BRIDGE_KEY=...               # optional: require "Authorization: Bearer ..."
```

Point any OpenAI client at `http://127.0.0.1:8787/v1`. Bind to loopback only; do not
expose the port, it uses your Devin session.

## API

- `GET /v1/models` - one entry per Devin model family (`devin models list`, cached 15 min;
  a stale copy is used if a refresh fails). Includes `context_window`, `max_output_tokens`,
  `reasoning` and `reasoning_efforts`.
- `POST /v1/chat/completions` - streaming (SSE) and non-streaming.
  - `model`: a family id (`swe-2`, `claude-opus-5`, ...) or an exact variant uid.
  - `reasoning_effort` (`none|minimal|low|medium|high|xhigh|max`) picks the variant of a
    family (`swe-2` + `max` -> `swe-2-max`); unsupported or absent -> the family default
    (high, then medium, ...). Priority/fast/lightning tiers are never chosen implicitly;
    request their uid explicitly.
  - Messages: system/developer (folded into Devin's system slot), user, assistant,
    tool; function tools and `tool_calls`; images as base64 `data:` URLs.
  - Reasoning is streamed as `reasoning_content`; the sealed signature as
    `reasoning_signature`. Send both back on the assistant message to let the model keep
    its own reasoning across turns (unsigned `reasoning_content` is replayed too).
  - `max_tokens` / `max_completion_tokens` (capped at the model limit), `stream_options.include_usage`,
    and `user` (stable value = same upstream session, better prompt-cache reuse).
  - Tool arguments are validated as a JSON object before the stream completes; a truncated
    call is an error, never a finish.
  - Other sampling fields are ignored (the Devin CLI's fixed sampling is used).

Models listed in the catalog may still be refused for your plan
(`This model is no longer available for your account`); try another model or effort.

## Not included

Responses API, embeddings, remote image URLs, importing a Devin Desktop sign-in
(run `devin auth login`), and per-model image capability checks.

## Development

```sh
cargo test --locked && cargo clippy --locked --all-targets -- -D warnings && cargo fmt --check
```

## License

MIT. See [LICENSE](LICENSE).
