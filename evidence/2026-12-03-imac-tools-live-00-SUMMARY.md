# TOOLS-WINGET / TOOLS-CONFIG live-fire on imac (2026-12-03)

User order: run install+configure+version full chain on imac, evidence here.

## Host facts
- imac = Windows host (os="windows" in fleet.toml), ssh lands in cmd.exe.
- Pre-state (01): claude 2.1.334 present, codex 0.173.0 present, opencode MISSING.
- Backups taken BEFORE any write (hashes recorded in 00 + 06):
  - ~/.claude/settings.json  -> settings.json.bak-20261203  (C62E24AE...)
  - ~/.codex/config.toml     -> config.toml.bak-20261203     (37DF0641...)

## Chain results
| step | file | result |
|---|---|---|
| pre inventory | 01 | opencode missing on imac (real install target) |
| install opencode | 02 | npm i -g @opencode/cli@latest -> OK, **opencode v2.4.3** fresh-session proof |
| install claude | 03 | winget Anthropic.ClaudeCode -> OK 2.1.334 + auto-configure 758 bytes |
| install codex | 04 | winget OpenAI.Codex -> OK 0.173.0 + auto-configure 24 bytes |
| post-verify | 05 | settings.json semantically EQUAL to backup; codex TOML landed verbatim; codex CLI healthy |
| restore+proofs | 06 | codex config.toml restored, hash == pre-test hash; 3/3 fresh-session versions OK |

## Notes a reviewer needs
1. **settings.json hash changed after configure** (C62E24AE -> 2CB85C82): expected —
   fleet renders the config from fleet.toml with its own formatting/key order.
   Semantic equality (every key/value identical, token-masked compare) was proven
   in 05; `claude --version` works after the rewrite (06).
2. **Codex config.toml is machine-managed by the Codex desktop app** (MSIX paths,
   plugins, mcp_servers). `tools configure` OVERWRITES the whole file by design,
   so fleet.toml's [tools-config.codex] stays minimal until a merge policy
   exists. The minimal write was verified landed (05) then restored bit-for-bit
   (06) to keep the desktop app intact — the write-proof stands, end state = pre-test.
3. **Secrets discipline**: ANTHROPIC_AUTH_TOKEN lives in fleet.toml
   [tools-config.claude.env]; all CLI/log output carries byte counts only — the
   value appears nowhere in these transcripts. Evidence files checked: no
   sk- prefixed string present (grep'd).
4. Version proof contract (the "OK: claude now missing" fix): installer exit 0
   is NOT success — `--version` must answer in a fresh session (02/03/04 all
   show the real version string, not "missing").
