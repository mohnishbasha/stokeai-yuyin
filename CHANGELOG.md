# Changelog

All notable changes to Yuyin are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html). `VERSION` is the single source of truth for the version number.

Sections: Added, Changed, Changed readings, Deprecated, Removed, Fixed, Security. "Changed readings" lists normalisation changes that alter how an existing input is spoken.

## [Unreleased]

### Added
<<<<<<< HEAD
- Browser audio decode tests (S3-T04, S3-T05; AU-17, AU-27): Playwright specs in Chromium, Firefox and WebKit decode and render (Firefox offline only; realtime graph in Chromium and WebKit) and play Ogg Opus, streamed WAV with the maximum-length header, and PCM wrapped in an `AudioBuffer`, all produced by `yuyin-audio` from a synthetic tone (`cargo run -p yuyin-audio --example browser_fixtures`, generated in the `visual-tests` job, nothing committed). Playwright WebKit is not Safari. Chrome, Firefox and Safari as shipped, ffplay and VLC remain manual (AU-25).
=======
- Listening sheet generator (S3-T15): `scripts/listening-sheet.sh` renders 40 original utterances (10 each for hi, hinglish, en-IN, en-US, `scripts/listening/utterances.tsv`) per public voice to `out/listening/{voice}/` through the registry, the text front end and the worker pool, and writes a `score-sheet.csv` per voice. With no public voice, or no real engine, it exits non-zero and writes nothing (owner decision #184 is open); `--dev` renders the `fake-` dev voices on `FakeEngine` to test the generator and marks the sheet `fake-dev`.
>>>>>>> origin/develop
- `GET /v1/speech/stream` (S3-T08): WebSocket text-to-speech with `start`, `text`, `flush` and `end` messages, header or first-message auth, text held until a clause boundary so partial words are never spoken, a 20,000 code point limit, 10 minute and 30 s idle limits, 20 s pings, and a stalled reader closed after 30 s while only its own stream is affected. Admission, ledger reservation and metrics attach through the `SpeechPolicy` hook of S3-T07.
- Admission control (S3-T09): a non-blocking semaphore sized to `capacity_streams` (from `config/capacity.toml` by `YUYIN_INSTANCE_CLASS`, lowered by `YUYIN_CAPACITY_STREAMS`, 8 in dev, refused at start-up when unmeasured elsewhere), 503 `at_capacity` with `Retry-After` from the median remaining time of active streams clamped to 1 to 10 s, and a permit released exactly once on every path. Replaces the fixed queue-full `Retry-After`.
- `POST /v1/speech` (S3-T07): streamed Opus, PCM and WAV over chunked HTTP with `X-Yuyin-*` headers and billed-characters and time-to-first-audio trailers, headers held until the first chunk or 300 ms, disconnect cancels synthesis, mid-stream failure aborts the connection, queue full maps to 503 `at_capacity`, and `serve` starts a worker pool on `FakeEngine` per `YUYIN_ENGINE`, `YUYIN_WORKER_THREADS` and `YUYIN_MAX_TEXT_CHARS`.
- Sprint 2 close: Playwright harness with 24 visual snapshots, axe checks on every route in both themes, and a Devanagari fixture page (S2-T08, S2-T09); console screens C1 to C10 on a typed mock data layer with `?state=` flags (S2-T05); component library with preview routes (S2-T02). Operator screens O1 to O7 on mock data with reason and confirmation on mock mutations (S2-T05 follow-up); a pulse line frame rate check under 4x CPU throttle (S2-T03).
- Built-in console auth (S2-T04, ADR-031): auth schema migration (`organizations`, `users`, `memberships`, `login_tokens`, `sessions`), the `yuyin-admin` operator command (`org create`, `user create`, `login-token issue`), single-use hashed login tokens with 15 minute expiry, server-side sessions in an HttpOnly Secure SameSite cookie, CSRF protection on mutations, owner/admin/developer/billing roles, an organization switcher, a proxy that redirects unauthenticated requests, and an `OPERATOR_USER_IDS` allowlist for `/operator`.
- Docs site shell (S2-T07): `apps/docs` is a static Next.js site with MDX pages for the six documentation screens, a sidebar, client-side search over an index built at build time, an API reference generated from `api/openapi.yaml`, and a changelog page built from `CHANGELOG.md`. CI fails if the reference cannot be generated.
- Pulse line (S2-T03): `PulseLine` canvas component driven by a mock audio stream, with a static level meter under `prefers-reduced-motion`, an `aria-hidden` line with a `role="status"` text alternative, forced-colours support, and a preview at `/preview/components/pulse-line`.
- Console shell (S2-T01): Next.js App Router app with route groups `(marketing)`, `(console)` and `(operator)`, Tailwind v4 CSS-variable design tokens, dark default and light theme with a toggle, self-hosted IBM Plex fonts including Devanagari, a `/healthz` route, a standalone console image, and a Lighthouse CI check.
- `yuyin-text` front end: Hindi and English number, currency, date and time, digit string, unit, percent, range, email, and URL verbalisation; acronym lexicon with tenant overrides; script and language tagging with a Roman Hindi lexicon; a segmenter with a short first segment; a 1,244-row golden corpus with `make golden` and `scripts/golden-add.sh`; property tests and a weekly fuzz job; and a purity check that keeps the crate free of I/O.
- Engine bake-off (`bench/engine-bakeoff/`), licence evidence (`docs/licences/`), and ADR-015 (Proposed, waiting on owner decision #184).
- `SynthesisEngine` trait with supporting types and a deterministic `FakeEngine` (sine sweep, configurable delay and chunk size, cancellation within 20 ms) in `yuyin-engine`.
- Local dev stack: `deploy/compose/docker-compose.dev.yml` (Postgres 16, Valkey, stripe-mock), `scripts/dev.sh`, `.env.development.example`, and a placeholder gateway serving `/healthz`.
- Monorepo scaffold: Rust workspace, Bun workspace, Python SDK placeholder.
- Version source of truth (`VERSION`) with `scripts/check-versions.sh` and `scripts/extract-changelog.sh`.
- Agent repository files: AGENTS.md, CLAUDE.md, SKILLS.md, SOUL.md, and four agent skills.
- Root `Makefile` with every target from ARCHITECTURE 16.1, `make help`, `scripts/setup.sh`, and a `tests/smoke` suite for `make smoke`.
- OpenAPI 3.1 skeleton at `api/openapi.yaml` covering every contract path, with Redocly lint (`bun run lint:openapi`) and a version check against `VERSION`.
- Legal files: proprietary `LICENSE`, draft `EULA.md`, `THIRD_PARTY_LICENSES.md`, `MODELS.md`, and the `licence-check` job (`scripts/licence-check.sh`, `deny.toml`).
- README with links to the spec docs and the owner checklist.
- Supply chain checks: Dependabot for five ecosystems, `scripts/audit.sh` (cargo audit, cargo deny, bun audit), a gitleaks config with a `yy_live_`/`yy_test_` rule, a pre-commit hook (`scripts/install-hooks.sh`), and the `security` workflow.
- CI workflow (`.github/workflows/ci.yml`) with lint and type-check on amd64 and arm64, unit, coverage gate (`scripts/coverage.sh`, `.coverage-thresholds.toml`), integration, contract, and e2e jobs.
- Container images: `deploy/docker/Dockerfile.gateway` (cargo-chef, `slim` and `full` targets, distroless, non-root, OCI labels), `Dockerfile.console`, `.dockerignore`, `yuyin-gateway healthcheck`, `make image` and `make image-multiarch`, and a native amd64 and arm64 `image-build` CI job.

### Changed
- The golden corpus floor (`MIN_ROWS`) is raised to 1,244 rows, and the `run-golden` skill prints the runner's own per-class table.

### Security
- `pin-project-lite` 0.2.17 (yanked) updated to 0.2.19, and the test-only `serde_yaml_ng` (unmaintained `unsafe-libyaml`, RUSTSEC-2024-0449) replaced by `serde-saphyr`.
