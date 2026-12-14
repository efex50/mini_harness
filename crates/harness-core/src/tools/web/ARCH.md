<!-- synced_at: 61aa028 -->
# Web tool internals

The web module backs read-only fetch and search and provides the browser's
restricted egress proxy. [Web contract](../../../API.md#toolsweb)

- Fetch validates each URL, resolves once, checks all returned IPs and passes
  the pinned socket address to `httpc`. It revalidates redirects with a
  bounded hop count and one overall time budget. It records the HTTP status
  and checks encoding, media and size before rendering text. The HTML tokenizer
  extracts readable text, titles and links without executing page code.
- Search uses the operator-configured SearXNG endpoint when set and uses
  DuckDuckGo when no endpoint is configured. The trusted local search endpoint is a separate
  input from a user-provided fetch URL. The result list is bounded and links
  are filtered before rendering.
- Fetched and searched material is untrusted. Output is redacted, capped,
  escaped against a closing data tag and wrapped in a data block. Challenge
  pages get explicit handling. Browser interactions also stop click and type
  while a challenge is present.
- On Unix the browser proxy listens on a private socket. It checks peer
  credentials, accepts CONNECT to port 443 by default, validates the
  destination and pins the outbound dial. Port 80 requires an explicit option. Connection count, idle time and
  total bytes are bounded. Dropping the handle closes the session and removes
  the socket.
