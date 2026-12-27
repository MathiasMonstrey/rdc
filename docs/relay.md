# Relay: machines outside your tailnet

`rdc share` lets a machine be controlled without Tailscale, an account or a config file. It
connects out to an `rdc relay` you host and shows a one-time code. Your agent uses that code.

```
agent ── MCP ──► rdc mcp --relay ── HTTPS + token ──► rdc relay ◄── WSS ── rdc share
```

## Set up

1. On a server, behind a proxy that terminates TLS and passes WebSockets:

   ```sh
   RDC_RELAY_TOKEN=$(cat token) rdc relay      # 127.0.0.1:7780; --bind to change
   ```

   Create the token once with `openssl rand -hex 32`.
2. Register the agent side with the same `RDC_RELAY_TOKEN` in its environment:
   `rdc mcp --relay https://relay.example.com`.
3. On the machine to control: `rdc share --relay https://relay.example.com`.
4. Give the agent the code. It calls the `connect` tool, then works as usual.

Close `rdc share` to end access.

A build with `RDC_DEFAULT_RELAY=https://relay.example.com` in its environment starts sharing
when it is run without arguments, for example by double-clicking `rdc.exe`. CI takes the value
from the repository variable of the same name.

## Rules

- A code works once and expires after 10 minutes. A session ends after 30 minutes without
  requests, or when either connection drops. Reconnecting needs a new code.
- Pairing and every request need the token. A code alone gives no access.
- `/share` is the only route without a token. At most 16 shares can wait for pairing.
- A paired client has `view`, `input` and `clipboard`.
- The shared machine runs the same routes, validation and audit log as `rdc serve`.
- A request that takes over 20 seconds fails without ending the session. Its action may still
  happen.

The relay and any TLS proxy in front of it can read screenshots and keystrokes in transit. The
relay stores and logs neither.
