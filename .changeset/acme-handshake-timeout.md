---
default: patch
---

# Time out stalled TLS handshakes on the ACME listener

The ACME listener now drops a client that hasn't finished its TLS handshake within 10 seconds, matching the
static-certificate listener, so idle connections no longer hold a task and a file descriptor indefinitely.
