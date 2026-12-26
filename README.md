# philia-rs-app-gscore

[GsCore (`Genshin-bots/gsuid_core`)](https://github.com/Genshin-bots/gsuid_core) application bridge plugin for [Philia (`TRSSo/philia-rs`)](https://github.com/TRSSo/philia-rs), implemented in Rust.

## Features

- **Dual Operating Modes**
  - `external`: Connects directly to an existing GsCore WebSocket endpoint (`ws_url` or `ws://{host}:{port}/ws/{ws_bot_id}`).
  - `managed`: Automatically installs (`git` + `uv sync --no-dev`), pre-seeds `data/config.json` atomically (`PORT` stored as a JSON string, preserving existing keys), preloads configured plugins, polls `/api/system/health`, and supervises the child process (exit code `51` intentional restart with `pending_dep_sync.json` handling, exit code `0` clean stop, crash-loop circuit breaker `5` in `120s`).
- **Faithful GsCore Wire Protocol**
  - Sends outbound frames as Binary UTF-8 JSON (`Message::Binary`) with 32 MiB frame/message limits.
  - Accepts both Binary and Text inbound frames.
  - Redacts `token=` query values in all logs and error messages.
  - Maps `user_pm` (`0` master, `1` superuser, `2` owner, `3` admin, `6` member), synthesizes QQ `qlogo` avatars when missing, forwards `reply` + `reply_id`, `image`/`record`/`video`/`file`, `node` merged forwards (depth `<= 3`), and `group_poke`/`user_poke` -> `meta-poke`.
  - Handles inbound `log_*` frames, `excute_ban_user`, `excute_delete_message`, `markdown` / `buttons` (`text_fallback` or `native`), and `echo` -> `recall_message_id` receipts.
- **Built-in Admin Commands (`GsCore 管理`)**
  - `/gscore status`
  - `/gscore restart`
  - `/gscore plugins`
  - `/gscore install <name_or_url>`
  - `/gscore update [name|all]`

## CLI Usage

```bash
# Generate starter config.yml
philia-rs-app-gscore init --mode external --ws-url ws://127.0.0.1:8765/ws/philia

# Validate configuration
philia-rs-app-gscore check config.yml

# Run the bridge
philia-rs-app-gscore run .

# Sync and verify philia.yml manifest schema
philia-rs-app-gscore export-schema --manifest --sync
philia-rs-app-gscore export-schema --manifest --check

# Manage local GsCore and plugins
philia-rs-app-gscore gscore install
philia-rs-app-gscore gscore update
philia-rs-app-gscore gscore status
philia-rs-app-gscore gscore plugin list
philia-rs-app-gscore gscore plugin install GenshinUID
```

## License

LGPL-3.0
