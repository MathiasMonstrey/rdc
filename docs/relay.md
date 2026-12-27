# Relay: machines outside your tailnet

`rdc share` lets a machine be controlled without Tailscale, an account or a config file. It
connects out to an `rdc relay` you host and shows a one-time code. Your agent uses that code.

```
agent ── MCP ──► rdc mcp --relay ── HTTPS + token ──► rdc relay ◄── WSS ── rdc share
```

## Set up

1. On a server, behind a proxy that terminates TLS and passes WebSockets:

   ```sh
   openssl rand -hex 32 | tr -d '\n' > token                  # stays on the agent's machine
   RDC_RELAY_TOKEN_SHA256=$(sha256sum < token | cut -d' ' -f1) rdc relay
   ```

   It listens on `127.0.0.1:7780`; `--bind` changes that. The relay needs only the hash. If all
   traffic arrives through a proxy, name its client address header, for example
   `--client-ip-header cf-connecting-ip`; the limits per address depend on it.
2. Register the agent side with the token itself as `RDC_RELAY_TOKEN` in its environment:
   `rdc mcp --relay https://relay.example.com`.
3. On the machine to control: `rdc share --relay https://relay.example.com`.
4. Give the agent the code. It calls the `connect` tool, then works as usual.

Close `rdc share` to end access. Its messages are in Dutch on a Dutch system, otherwise in English.

A build with `RDC_DEFAULT_RELAY=https://relay.example.com` in its environment starts sharing
when it is run without arguments, for example by double-clicking `rdc.exe`. CI takes the value
from the repository secret of the same name.

`contrib/rdc-relay.service` is a locked-down systemd unit for `rdc relay`.

`--download rdc.exe` adds a page at `/` where the person at that machine can get the program, in Dutch or English.

## claude.ai and other hosted agents

A hosted agent cannot run `rdc mcp`, so the relay can serve MCP itself at `/mcp`:

```sh
RDC_RELAY_MCP_TOKEN_SHA256=... rdc relay --client-ip-header cf-connecting-ip \
  --mcp-host relay.example.com --mcp-from 160.79.104.0/21 --mcp-from 153.61.216.0/21
```

- Use a second token. It works on `/mcp` only, and the first one does not work there.
- `--mcp-from` limits the networks. The ones above are where
  [Anthropic's connectors](https://platform.claude.com/docs/en/api/ip-addresses) call from; every
  Anthropic customer shares them, so the token still matters.
- In claude.ai, add a custom connector for `https://relay.example.com/mcp` with the request header
  `Authorization: Bearer TOKEN`.
- `connect` returns a key that every other tool needs, so one conversation cannot use a computer
  that another one connected to.
- There are no clipboard tools, and screenshots are JPEGs that fit claude.ai's result limit.

## Rules

- A code works once and expires after 10 minutes. A session ends after 15 minutes without
  requests, after 2 hours, or when either connection drops. Reconnecting needs a new code.
- Pairing and every request need the token. A code alone gives no access.
- Ten wrong codes within 10 minutes stop pairing for that token until those 10 minutes have passed.
- Only `/share` and the download page work without a token. At most 64 shares can wait for
  pairing, 3 per address (per /48 for IPv6).
- A paired client has `view` and `input`; `rdc share --clipboard` adds `clipboard`.
- The shared machine runs the same routes, validation and audit log as `rdc serve`.
- A request that takes over 20 seconds fails without ending the session. Its action may still
  happen.
- Replies are limited: 32 MiB for an image, 256 KiB for window lists, 4 KiB for errors.

The relay and any TLS proxy in front of it can read screenshots and keystrokes in transit. The
relay stores and logs neither.
