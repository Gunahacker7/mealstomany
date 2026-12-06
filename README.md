# MealsToMany

**Rescued food · Feeds many · Reduce wastage.**

Built for **Arbiter Hacks V1** (Devpost) — Theme Track: **Rethinking Waste**.

## The problem

Every evening, bakeries, restaurants, hotels and supermarkets throw away food that is still perfectly edible — the bread that didn't sell, the biryani cooked for a lunch crowd that never came, the milk packs a day from expiry. A few streets away, shelters and old-age homes buy food on thin budgets or turn people away. The food exists minutes from the need; what's missing is a fast, same-evening match before the food becomes waste.

## What MealsToMany does

One core flow, three steps:

1. **Donors list surplus in under a minute** — item, how many servings, a pickup window. No accounts, no payments, no fleet.
2. **NGOs see live listings sorted by distance + quantity fit** — each NGO picks up food near its own route, sized to what it can actually carry and serve. First claim wins, and the claimant gets a 4-digit pickup code.
3. **Pickup is confirmed with the code** — the donor enters the code the NGO shows at handover; the listing closes and the meals are logged to a public impact counter.

## How impact is measured

- **Meals diverted** = total servings across all confirmed pickups.
- **Food waste avoided (kg)** = meals diverted × **0.4 kg**, a conservative average weight of one served meal.
- Both figures are shown live on the home page, alongside a log of recent diversions.

Demo data is seeded for Chennai: 6 donors (bakeries, a hotel, a supermarket, a mess, a restaurant) and 4 NGOs across Nungambakkam, T Nagar, Velachery, Kolathur, Anna Nagar and Avadi, with a simulated week of completed pickups so the counter starts from real-looking history.

## Stack

- **Rust** with the **Axum 0.7** web framework (Tokio runtime)
- Server-rendered HTML with inline CSS — no JavaScript framework, no build step beyond Cargo
- **SQLite** persistence via `rusqlite` (bundled SQLite) — donors, NGOs, listings, completed pickups and the impact counter all live in one database file and survive restarts
- Structured logging with `tracing` / `tracing-subscriber`
- Distances computed with the haversine formula from seeded area coordinates
- The logo in `assets/logo.jpg` is embedded into the binary at compile time (`include_bytes!`) and served at `/logo.jpg` (also the favicon)

## Production setup

### Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `PORT` | `3000` | TCP port the server listens on (`0.0.0.0`). |
| `DATABASE_PATH` | `./mealstomany.db` | SQLite database file location. Point it at a persistent volume in production. |
| `RUST_LOG` | `info` | Log level / filter for `tracing-subscriber` (e.g. `debug`, `mealstomany=trace`). |

### Run locally

```bash
cargo build --release
./target/release/mealstomany
# custom configuration:
PORT=8080 DATABASE_PATH=/var/data/mealstomany.db RUST_LOG=debug ./target/release/mealstomany
```

Or during development: `cargo run --release`.

Open http://localhost:3000 (or your `PORT`).

### Run with Docker

```bash
docker build -t mealstomany .
docker run -d --name mealstomany -p 3000:3000 -v mealstomany-data:/data mealstomany
```

The image is a multi-stage build (Rust builder → slim Debian runtime), runs as a non-root user, and stores the database at `/data/mealstomany.db` inside the container — mount a volume at `/data` (as above) so data survives container replacement.

### Health check

```bash
curl http://localhost:3000/health
# → OK mealstomany v0.1.0
```

`GET /health` returns HTTP 200 with a body containing `OK` and the app version — suitable for load-balancer / orchestrator liveness probes.

### How persistence works

- On startup the app opens (creating if needed) the SQLite file at `DATABASE_PATH` and creates the tables if they don't exist: `donors`, `ngos`, `listings`, `completed_pickups`, and `impact_counters`.
- The Chennai demo dataset is seeded **only when the database is empty** (first run). Restarting against an existing database never reseeds or resets anything — listings, claims, completed pickups and the impact total are all read back from disk.
- The impact counter is a persisted row, incremented in the same flow that confirms a pickup, so it is exact across restarts rather than recomputed from page state.

### How pickup-code lockout works

Brute-forcing the 4-digit pickup code is rate-limited by lockout:

- Every wrong code on a claimed listing increments a persisted `failed_attempts` counter in SQLite.
- After **5 wrong attempts** the listing is marked `locked`. A locked listing rejects **all** further confirmation attempts — even with the correct code — and the UI shows it as locked so the donor and NGO can sort the handover out directly.
- A successful confirmation before the limit closes the listing normally and logs the meals to the impact counter.

### Robustness & security basics

- All form input is validated: donor/NGO must exist, item and pickup window must be non-empty, servings must be within **1–10,000**. Bad input gets an HTTP 400 with a friendly HTML error page; a missing listing gets a 404.
- No panics on user-controlled input paths.
- Every response carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, and `Referrer-Policy: no-referrer`.
- Request bodies are capped at 16 KiB (`DefaultBodyLimit`).
- The server shuts down gracefully on Ctrl-C and on SIGTERM.

### Tests

```bash
cargo test
```

The test suite runs against in-memory SQLite databases (one per test, so the real database file is never touched) and covers: the claim flow issuing a pickup code, a wrong code being rejected, the correct code confirming a pickup, the impact counter incrementing by the listing's servings, lockout after 5 wrong code attempts, and listing-input validation.

## Try the flow

1. On the home page, pick an NGO (e.g. **Karunai Children's Home**) and click **Claim this food** on a listing — note the pickup code.
2. Scroll to **Donor pickups**, pick the matching donor, enter the code and **Confirm handover**.
3. Watch the listing close, the diversion appear in **Recently diverted**, and the impact counter rise.

## What's next (v2 ideas)

Real donor/NGO accounts, push notifications at listing time, multi-city support, and integrations with food-delivery surplus streams.
