# The README's dashboard animation

`docs/assets/dashboard.png` is an animated PNG of the dashboard with two weeks of made-up traffic.
To make it again after the dashboard changes:

1. Start PostgreSQL (`make pg-up`), create a database `lv_demo_readme` owned by a role without
   `BYPASSRLS` (as `scripts/dashboard-e2e.sh` does), and build the gateway, the mock provider and the
   dashboard (`cargo build --release -p lv-gateway -p lv-mock-provider`, `npx next build` in `dashboard/`).
2. Start the mock provider (`MOCK_PORT=19998 lv-mock-provider`), then the gateway with
   [`llmvega.yaml`](llmvega.yaml) (`DEMO_WAL_DIR` set to an empty directory; `llmvega migrate` first),
   and the dashboard's standalone server on port 13001 with `LLMVEGA_API_URL=http://127.0.0.1:14001`.
3. `python3 -I seed.py` makes the people, teams, keys and budgets, and sends 14 days of traffic through
   the mock, moving each day's requests back in time as it goes. It needs `psql` on the path, and
   `DEMO_ADMIN_DATABASE_URL` if the database is not the default above.
4. From `dashboard/`: `PLAYWRIGHT_BROWSERS_PATH=… node ../scripts/readme-demo/record.cjs <frames dir>`
   signs in and saves the frames with how long each is shown.
5. `python3 -I apng.py <frames dir>/frames.json ../../docs/assets/dashboard.png` joins them into an
   animated PNG, which GitHub and browsers play like a GIF, without re-encoding the frames.

The models are served by the mock provider; each deployment's `slow-<ms>` directive gives it a
realistic latency, and `prices` gives it the catalog's real prices.
