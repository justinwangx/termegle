# Client & Worker Releases

## Local Build

1. On macOS, set `export MACOSX_DEPLOYMENT_TARGET=12.0`.
2. Provide the client attestation key matching the Worker's `CLIENT_KEY` secret via `TERMEGLE_CLIENT_KEY` (stored locally in gitignored `.env.client`):
   ```sh
   TERMEGLE_CLIENT_KEY="$(cat .env.client)" cargo build --locked --release --bin termegle
   ```
3. Run tests and verify zero warnings:
   ```sh
   cargo test --locked --offline
   ```
4. Optionally package and rehearse the installer locally with `sh scripts/package.sh` (outputs to `target/dist/`).

## Worker Deployment (`worker/`)

The Cloudflare Worker (`termegle`) requires:
- Durable Object binding `MATCHMAKER` (`MatchmakerDO`) — global matchmaking & auth
- Durable Object binding `ROOM` (`RoomDO`) — per-call horizontal E2EE media relay
- R2 bucket binding `RELEASES` (`termegle-releases`)
- Encrypted Worker secrets:
  - `X_CLIENT_ID` — X OAuth 2.0 Client ID
  - `X_CLIENT_SECRET` — X OAuth 2.0 Client Secret
  - `AUTH_SECRET` — 32+ byte HMAC key for signing session & room tokens
  - `CLIENT_KEY` — 32+ byte HMAC key matching build-time `TERMEGLE_CLIENT_KEY`
  - `ADMIN_KEY` — secret bearer token protecting `/admin/metrics`, `/admin/reports`, and `/admin/ban`
- Optional kill-switch variable:
  - `SHUTDOWN_MESSAGE` — When set (via Cloudflare Dashboard or `npx wrangler secret put SHUTDOWN_MESSAGE`), instantly pauses/sunsets all endpoints with zero code deploy: `/ws` delivers your message cleanly inside the client's centered Notice box, `/` and `/auth/x*` show a monochrome sunset page, and `/install.sh` + `/dl/*` return `410 Gone`. Delete the variable to resume.

Deploy from `worker/`:
```sh
npm ci
npm run deploy
```

## Publishing Binaries

Binaries and `.sha256` checksums are served from R2 (`termegle-releases`) via `/dl/:asset`, keeping distribution fast and independent of GitHub repository visibility.

For automated multi-platform releases via GitHub Actions (`.github/workflows/release.yml`), configure repository secrets:
- `CLOUDFLARE_ACCOUNT_ID`
- `CLOUDFLARE_API_TOKEN` (R2 write access to `termegle-releases`)
- `TERMEGLE_CLIENT_KEY` (embedded at compile time)

Pushing a `vX.Y.Z` tag builds macOS and Linux binaries, uploads them with SHA-256 checksums to `releases/vX.Y.Z/`, and updates the `latest` pointer in R2.

Verify a live rollout:
```sh
curl -fsSL https://termegle.com/install.sh | sh && termegle --local
```
