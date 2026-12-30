# Security Policy

## Supported versions

Only the latest release receives security fixes. The legacy Go version (v0.3.0 and earlier)
is unsupported.

## Reporting a vulnerability

Do not put vulnerability details in a public issue. If the repository's **Security** tab
offers **Report a vulnerability**, use it. Otherwise open an issue that only asks a maintainer
for a private contact, with no technical details.

Never attach `pairing.json` or an exported invitation file: both contain the group key.

## Security model

- Every node in a group shares one 256-bit invitation token. Audio, feedback and discovery
  messages are authenticated with keys derived from it, and replayed packets are rejected.
- All nodes holding the invitation trust each other. To remove one, run `pair --rotate` on the
  receiver, pair the remaining nodes again and restart them.
- The control interface listens on localhost only and requires the same token.
- remote-au is designed for a trusted LAN. Do not forward its ports to the internet.
