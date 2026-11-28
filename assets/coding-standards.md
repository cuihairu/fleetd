# CODING STANDARDS (auto-injected by fleetd — read first)

1. Comments: **English only**. New comments in English; when touching an existing
   file, translate its Chinese comments in place.
2. String formatting: Python=f-strings (`f'...'`); no percent-formatting in new code.
3. Rust: no hand-rolled protocol frames — use official SDKs (rmcp/lsp-server).
4. Every atomic task: implement → test green → commit → check off todo with hash.
5. Never start/stop services or GUI apps outside the dispatch instructions.
