---
default: patch
---

# Time out stalled TLS handshakes on the ACME listener

The `[acme]` listener now closes a connection whose TLS handshake hasn't finished within 10 seconds, the same limit the
`[tls]` listener applies.
