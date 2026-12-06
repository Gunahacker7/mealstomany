use axum::{
    extract::{DefaultBodyLimit, Form, Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    extract::Request,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::cmp::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

/// Guna's supplied MealsToMany logo (heart / cloche / people / truck).
static LOGO: &[u8] = include_bytes!("../assets/logo.jpg");

async fn logo() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/jpeg")], LOGO)
}

// ---------- Static reference data (also seeded into SQLite on first run) ----------

#[derive(Clone)]
struct Area {
    name: &'static str,
    lat: f64,
    lng: f64,
}

#[derive(Clone)]
struct Donor {
    id: i64,
    name: &'static str,
    kind: &'static str,
    area: usize, // index into AREAS
}

#[derive(Clone)]
struct Ngo {
    id: i64,
    name: &'static str,
    area: usize,
    capacity: u32, // servings they can take in one pickup
}

const AREAS: &[Area] = &[
    Area { name: "Nungambakkam", lat: 13.0569, lng: 80.2425 },
    Area { name: "T Nagar", lat: 13.0418, lng: 80.2341 },
    Area { name: "Velachery", lat: 12.9815, lng: 80.2180 },
    Area { name: "Kolathur", lat: 13.1247, lng: 80.2130 },
    Area { name: "Anna Nagar", lat: 13.0850, lng: 80.2101 },
    Area { name: "Avadi", lat: 13.1143, lng: 80.1487 },
];

const DONORS: &[Donor] = &[
    Donor { id: 1, name: "Annapoorani Bakery", kind: "Bakery", area: 0 },
    Donor { id: 2, name: "Hotel Saravana Grand", kind: "Hotel", area: 1 },
    Donor { id: 3, name: "FreshMart Supermarket", kind: "Supermarket", area: 2 },
    Donor { id: 4, name: "Sri Murugan Mess", kind: "Restaurant", area: 3 },
    Donor { id: 5, name: "Cake Square", kind: "Bakery", area: 4 },
    Donor { id: 6, name: "GreenLeaf Restaurant", kind: "Restaurant", area: 5 },
];

const NGOS: &[Ngo] = &[
    Ngo { id: 1, name: "Hope Shelter Home", area: 3, capacity: 60 },
    Ngo { id: 2, name: "Karunai Children's Home", area: 0, capacity: 40 },
    Ngo { id: 3, name: "Annai Old Age Home", area: 2, capacity: 35 },
    Ngo { id: 4, name: "Sevai Maiyam Community Kitchen", area: 5, capacity: 100 },
];

const MAX_FAILED_CODE_ATTEMPTS: i64 = 5;
const MAX_SERVINGS: u32 = 10_000;

fn donor_opt(id: i64) -> Option<&'static Donor> {
    DONORS.iter().find(|d| d.id == id)
}
fn ngo_opt(id: i64) -> Option<&'static Ngo> {
    NGOS.iter().find(|n| n.id == id)
}

fn haversine_km(a: &Area, b: &Area) -> f64 {
    let r = 6371.0;
    let dlat = (b.lat - a.lat).to_radians();
    let dlng = (b.lng - a.lng).to_radians();
    let la1 = a.lat.to_radians();
    let la2 = b.lat.to_radians();
    let h = (dlat / 2.0).sin().powi(2) + la1.cos() * la2.cos() * (dlng / 2.0).sin().powi(2);
    2.0 * r * h.sqrt().asin()
}

// ---------- Persisted domain rows ----------

#[derive(Clone, PartialEq, Debug)]
enum ListingStatus {
    Available,
    Claimed,
    Completed,
}

#[derive(Clone, Debug)]
struct Listing {
    id: i64,
    donor_id: i64,
    item: String,
    servings: u32,
    window: String,
    status: ListingStatus,
    claimed_ngo_id: Option<i64>,
    pickup_code: Option<String>,
    // Persisted for the lockout logic (read/written in SQL); not rendered.
    #[allow(dead_code)]
    failed_attempts: i64,
    locked: bool,
}

#[derive(Clone, Debug)]
struct Completed {
    item: String,
    servings: u32,
    donor: String,
    ngo: String,
    when: String,
}

/// Match score for an NGO viewing a listing: distance first, with a small
/// penalty for servings beyond the NGO's one-pickup capacity.
fn match_score(ngo: &Ngo, listing: &Listing) -> f64 {
    let (Some(d), Some(ngo_area), Some(donor_area)) = (
        donor_opt(listing.donor_id),
        AREAS.get(ngo.area),
        donor_opt(listing.donor_id).and_then(|d| AREAS.get(d.area)),
    ) else {
        return f64::MAX;
    };
    let _ = d;
    let dist = haversine_km(ngo_area, donor_area);
    let overflow = listing.servings.saturating_sub(ngo.capacity) as f64;
    dist + overflow * 0.05
}

fn pickup_code(listing_id: i64, servings: u32, ngo_id: i64) -> String {
    let v = (listing_id.wrapping_mul(733)
        + servings as i64 * 31
        + ngo_id.wrapping_mul(17))
    .rem_euclid(10_000);
    format!("{:04}", v)
}

// ---------- SQLite storage ----------

struct AppState {
    db: Mutex<Connection>,
}

type Shared = Arc<AppState>;

fn lock_db(state: &Shared) -> MutexGuard<'_, Connection> {
    // Recover from a poisoned mutex instead of panicking in a request path.
    state.db.lock().unwrap_or_else(|e| e.into_inner())
}

fn init_db(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS donors (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            area_idx INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS ngos (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            area_idx INTEGER NOT NULL,
            capacity INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS listings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            donor_id INTEGER NOT NULL REFERENCES donors(id),
            item TEXT NOT NULL,
            servings INTEGER NOT NULL,
            pickup_window TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'available'
                CHECK (status IN ('available','claimed','completed')),
            claimed_ngo_id INTEGER REFERENCES ngos(id),
            pickup_code TEXT,
            failed_attempts INTEGER NOT NULL DEFAULT 0,
            locked INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS completed_pickups (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            listing_id INTEGER,
            item TEXT NOT NULL,
            servings INTEGER NOT NULL,
            donor_name TEXT NOT NULL,
            ngo_name TEXT NOT NULL,
            when_label TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS impact_counters (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            total_meals INTEGER NOT NULL DEFAULT 0,
            total_pickups INTEGER NOT NULL DEFAULT 0
        );
        INSERT OR IGNORE INTO impact_counters (id, total_meals, total_pickups)
            VALUES (1, 0, 0);
        "#,
    )?;

    let donor_count: i64 = conn.query_row("SELECT COUNT(*) FROM donors", [], |r| r.get(0))?;
    if donor_count > 0 {
        return Ok(()); // already seeded / has real data — never reseed
    }

    // First run only: seed the demo dataset.
    let mut seed_sql = String::new();
    for d in DONORS {
        seed_sql.push_str(&format!(
            "INSERT INTO donors (id, name, kind, area_idx) VALUES ({}, '{}', '{}', {});\n",
            d.id,
            d.name.replace('\'', "''"),
            d.kind.replace('\'', "''"),
            d.area
        ));
    }
    for n in NGOS {
        seed_sql.push_str(&format!(
            "INSERT INTO ngos (id, name, area_idx, capacity) VALUES ({}, '{}', {}, {});\n",
            n.id,
            n.name.replace('\'', "''"),
            n.area,
            n.capacity
        ));
    }
    let seed_listings: [(i64, &str, u32, &str); 8] = [
        (1, "Assorted breads & buns", 40, "Today 8:00–9:00 PM"),
        (2, "Vegetable biryani", 120, "Today 9:00–10:00 PM"),
        (3, "Fruit & milk packs", 60, "Today 7:30–8:30 PM"),
        (4, "Idli & sambar", 50, "Today 8:30–9:30 PM"),
        (5, "Cake slices & pastries", 35, "Today 8:00–9:00 PM"),
        (6, "Chapathi & kurma", 45, "Today 9:00–10:00 PM"),
        (1, "Croissants & puffs", 25, "Today 9:30–10:30 PM"),
        (3, "Curd rice cups", 55, "Today 8:00–9:00 PM"),
    ];
    for (donor_id, item, servings, window) in seed_listings {
        seed_sql.push_str(&format!(
            "INSERT INTO listings (donor_id, item, servings, pickup_window, status) VALUES ({}, '{}', {}, '{}', 'available');\n",
            donor_id,
            item.replace('\'', "''"),
            servings,
            window.replace('\'', "''")
        ));
    }
    let seed_done: [(&str, u32, &str, &str, &str); 7] = [
        ("Sambar rice", 80, "Hotel Saravana Grand", "Sevai Maiyam Community Kitchen", "Mon"),
        ("Bread loaves", 45, "Annapoorani Bakery", "Karunai Children's Home", "Tue"),
        ("Tomato rice", 60, "Sri Murugan Mess", "Hope Shelter Home", "Wed"),
        ("Sandwich packs", 38, "FreshMart Supermarket", "Annai Old Age Home", "Thu"),
        ("Lemon rice", 72, "GreenLeaf Restaurant", "Sevai Maiyam Community Kitchen", "Fri"),
        ("Pastry boxes", 30, "Cake Square", "Karunai Children's Home", "Sat"),
        ("Upma & kesari", 87, "Hotel Saravana Grand", "Hope Shelter Home", "Sun"),
    ];
    let mut seeded_meals: i64 = 0;
    for (item, servings, donor_name, ngo_name, when) in seed_done {
        seeded_meals += servings as i64;
        seed_sql.push_str(&format!(
            "INSERT INTO completed_pickups (item, servings, donor_name, ngo_name, when_label) VALUES ('{}', {}, '{}', '{}', '{}');\n",
            item.replace('\'', "''"),
            servings,
            donor_name.replace('\'', "''"),
            ngo_name.replace('\'', "''"),
            when
        ));
    }
    seed_sql.push_str(&format!(
        "UPDATE impact_counters SET total_meals = {}, total_pickups = {} WHERE id = 1;\n",
        seeded_meals,
        seed_done.len()
    ));
    conn.execute_batch(&seed_sql)?;
    tracing::info!("seeded demo dataset into SQLite (first run)");
    Ok(())
}

fn open_state(db_path: &str) -> Result<Shared, String> {
    let conn = Connection::open(db_path).map_err(|e| format!("cannot open database '{db_path}': {e}"))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
        .map_err(|e| format!("cannot configure database: {e}"))?;
    init_db(&conn).map_err(|e| format!("cannot initialise database: {e}"))?;
    Ok(Arc::new(AppState { db: Mutex::new(conn) }))
}

fn load_listings(conn: &Connection) -> rusqlite::Result<Vec<Listing>> {
    let mut stmt = conn.prepare(
        "SELECT id, donor_id, item, servings, pickup_window, status, claimed_ngo_id, pickup_code, failed_attempts, locked FROM listings ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        let status_s: String = r.get(5)?;
        Ok(Listing {
            id: r.get(0)?,
            donor_id: r.get(1)?,
            item: r.get(2)?,
            servings: r.get::<_, i64>(3)? as u32,
            window: r.get(4)?,
            status: match status_s.as_str() {
                "claimed" => ListingStatus::Claimed,
                "completed" => ListingStatus::Completed,
                _ => ListingStatus::Available,
            },
            claimed_ngo_id: r.get(6)?,
            pickup_code: r.get(7)?,
            failed_attempts: r.get(8)?,
            locked: r.get::<_, i64>(9)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn load_completed(conn: &Connection) -> rusqlite::Result<Vec<Completed>> {
    let mut stmt = conn.prepare(
        "SELECT item, servings, donor_name, ngo_name, when_label FROM completed_pickups ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Completed {
            item: r.get(0)?,
            servings: r.get::<_, i64>(1)? as u32,
            donor: r.get(2)?,
            ngo: r.get(3)?,
            when: r.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn impact_total_meals(conn: &Connection) -> i64 {
    conn.query_row("SELECT total_meals FROM impact_counters WHERE id = 1", [], |r| r.get(0))
        .unwrap_or(0)
}

// ---------- Core claim / confirm logic (shared by handlers and tests) ----------

#[derive(Debug, PartialEq)]
enum ClaimOutcome {
    Claimed { code: String },
    Taken,
    NotFound,
}

fn claim_listing(conn: &Connection, listing_id: i64, ngo_id: i64) -> ClaimOutcome {
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT status, servings FROM listings WHERE id = ?1",
            params![listing_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    let Some((status, servings)) = row else {
        return ClaimOutcome::NotFound;
    };
    if status != "available" {
        return ClaimOutcome::Taken;
    }
    let code = pickup_code(listing_id, servings as u32, ngo_id);
    match conn.execute(
        "UPDATE listings SET status = 'claimed', claimed_ngo_id = ?1, pickup_code = ?2, failed_attempts = 0, locked = 0 WHERE id = ?3 AND status = 'available'",
        params![ngo_id, code, listing_id],
    ) {
        Ok(1) => ClaimOutcome::Claimed { code },
        _ => ClaimOutcome::Taken,
    }
}

#[derive(Debug, PartialEq)]
enum ConfirmOutcome {
    Confirmed,
    WrongCode { attempts: i64, locked: bool },
    Locked,
    NotClaimed,
    NotFound,
}

fn confirm_pickup(conn: &Connection, listing_id: i64, supplied_code: &str) -> ConfirmOutcome {
    let row = conn
        .query_row(
            "SELECT status, pickup_code, failed_attempts, locked, servings, item, donor_id, claimed_ngo_id FROM listings WHERE id = ?1",
            params![listing_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten();
    let Some((status, stored_code, attempts, locked, servings, item, donor_id, ngo_id)) = row else {
        return ConfirmOutcome::NotFound;
    };
    if locked != 0 {
        return ConfirmOutcome::Locked;
    }
    if status != "claimed" {
        return ConfirmOutcome::NotClaimed;
    }
    let Some(expected) = stored_code else {
        return ConfirmOutcome::NotClaimed;
    };
    if supplied_code.trim() != expected {
        let new_attempts = attempts + 1;
        let now_locked = new_attempts >= MAX_FAILED_CODE_ATTEMPTS;
        let _ = conn.execute(
            "UPDATE listings SET failed_attempts = ?1, locked = ?2 WHERE id = ?3",
            params![new_attempts, now_locked as i64, listing_id],
        );
        return ConfirmOutcome::WrongCode { attempts: new_attempts, locked: now_locked };
    }
    // Correct code: close the listing, log the pickup, bump the persisted impact counter.
    let donor_name = donor_opt(donor_id).map(|d| d.name).unwrap_or("Donor");
    let ngo_name = ngo_id.and_then(ngo_opt).map(|n| n.name).unwrap_or("NGO");
    let updated = conn.execute(
        "UPDATE listings SET status = 'completed' WHERE id = ?1 AND status = 'claimed'",
        params![listing_id],
    );
    match updated {
        Ok(1) => {}
        _ => return ConfirmOutcome::NotClaimed,
    }
    if let Err(e) = conn.execute(
        "INSERT INTO completed_pickups (listing_id, item, servings, donor_name, ngo_name, when_label) VALUES (?1, ?2, ?3, ?4, ?5, 'Just now')",
        params![listing_id, item, servings, donor_name, ngo_name],
    ) {
        tracing::error!(error = %e, listing_id, "failed to log completed pickup");
    }
    if let Err(e) = conn.execute(
        "UPDATE impact_counters SET total_meals = total_meals + ?1, total_pickups = total_pickups + 1 WHERE id = 1",
        params![servings],
    ) {
        tracing::error!(error = %e, listing_id, "failed to update impact counter");
    }
    ConfirmOutcome::Confirmed
}

// ---------- Helpers ----------

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn error_page(status: StatusCode, title: &str, message: &str) -> Response {
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{} — MealsToMany</title>
<link rel="icon" type="image/jpeg" href="/logo.jpg"><style>{}</style></head>
<body>
<header><div class="wrap"><div class="brand"><img class="logo-img" src="/logo.jpg" alt="MealsToMany logo">
<div><div class="logo">Meals<span>To</span>Many</div>
<div class="tag">Rescued food · Feeds many · Reduce wastage</div></div></div></div></header>
<main class="wrap"><section><div class="msg msg-err"><b>{}</b><br>{}</div>
<p style="margin-top:16px"><a href="/">← Back to the home page</a></p></section></main>
<footer>MealsToMany · Built for Arbiter Hacks V1 (Theme: Rethinking Waste) · Demo data — Chennai, India</footer>
</body></html>"#,
        esc(title),
        CSS,
        esc(title),
        esc(message)
    );
    (status, Html(body)).into_response()
}

fn db_error_response() -> Response {
    error_page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong",
        "We hit a storage problem. Please try again in a moment.",
    )
}

const CSS: &str = r#"
* { box-sizing: border-box; margin: 0; padding: 0; }
body { font-family: -apple-system, 'Segoe UI', Roboto, sans-serif; background: #FFF8F0; color: #33302B; }
header { background: linear-gradient(135deg, #E8762D, #D95F1E); color: #fff; padding: 20px 16px 26px; }
.wrap { max-width: 960px; margin: 0 auto; }
.brand { display: flex; align-items: center; gap: 14px; }
.logo-img { width: 64px; height: 64px; border-radius: 50%; object-fit: cover; background: #fff; box-shadow: 0 2px 8px rgba(0,0,0,.25); flex: none; }
.logo { font-size: 28px; font-weight: 800; letter-spacing: -0.5px; }
.logo span { color: #FFE3B3; }
.tag { opacity: .92; margin-top: 4px; font-size: 15px; }
.impact { display: flex; gap: 12px; margin: -16px auto 8px; padding: 0 16px; max-width: 960px; }
.stat { flex: 1; background: #fff; border-radius: 14px; box-shadow: 0 2px 10px rgba(0,0,0,.08); padding: 16px; text-align: center; border-top: 4px solid #2F7D32; }
.stat b { font-size: 30px; color: #2F7D32; display: block; }
.stat small { color: #777; font-size: 13px; }
main { padding: 8px 16px 32px; }
section { margin-top: 28px; }
h2 { font-size: 20px; margin-bottom: 6px; color: #B34A12; }
.sub { color: #777; font-size: 14px; margin-bottom: 12px; }
.grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(270px, 1fr)); gap: 12px; }
.card { background: #fff; border-radius: 14px; padding: 16px; box-shadow: 0 2px 8px rgba(0,0,0,.06); border-left: 5px solid #E8762D; }
.card h3 { font-size: 17px; margin-bottom: 4px; }
.meta { font-size: 13.5px; color: #666; line-height: 1.55; }
.badge { display: inline-block; font-size: 12px; font-weight: 700; padding: 2px 9px; border-radius: 20px; margin: 6px 6px 0 0; }
.b-fit { background: #E5F3E5; color: #2F7D32; }
.b-dist { background: #FDEBD9; color: #B34A12; }
.b-claimed { background: #FFF3CD; color: #856404; }
.btn { display: inline-block; border: none; cursor: pointer; font-size: 15px; font-weight: 700; padding: 10px 18px; border-radius: 10px; margin-top: 10px; width: 100%; }
.btn-orange { background: #E8762D; color: #fff; }
.btn-green { background: #2F7D32; color: #fff; }
.btn:disabled { background: #ccc; cursor: default; }
form.panel { background: #fff; border-radius: 14px; padding: 18px; box-shadow: 0 2px 8px rgba(0,0,0,.06); }
label { display: block; font-size: 13.5px; font-weight: 600; margin: 12px 0 4px; }
input, select { width: 100%; padding: 10px; border: 1.5px solid #ddd; border-radius: 9px; font-size: 15px; background: #fff; }
.picker { display: flex; flex-wrap: wrap; gap: 8px; margin-bottom: 12px; }
.picker a { text-decoration: none; font-size: 13.5px; font-weight: 600; padding: 7px 13px; border-radius: 20px; background: #fff; color: #B34A12; border: 1.5px solid #E8762D; }
.picker a.on { background: #E8762D; color: #fff; }
.msg { border-radius: 10px; padding: 12px 16px; margin-top: 16px; font-size: 14.5px; font-weight: 600; }
.msg-ok { background: #E5F3E5; color: #2F7D32; }
.msg-err { background: #FDE8E8; color: #9B1C1C; }
.code { font-size: 22px; font-weight: 800; letter-spacing: 4px; color: #B34A12; }
.done-list { background: #fff; border-radius: 14px; padding: 8px 18px; box-shadow: 0 2px 8px rgba(0,0,0,.06); }
.done-list div { padding: 9px 0; border-bottom: 1px solid #f0e8de; font-size: 14.5px; }
.done-list div:last-child { border-bottom: none; }
footer { text-align: center; color: #999; font-size: 13px; padding: 18px 16px 30px; }
.inline-form { display: flex; gap: 8px; margin-top: 10px; }
.inline-form input { flex: 1; }
.inline-form .btn { width: auto; margin-top: 0; }
"#;

// ---------- Handlers ----------

#[derive(Deserialize, Default)]
struct Params {
    ngo: Option<i64>,
    donor: Option<i64>,
    msg: Option<String>,
}

async fn health() -> impl IntoResponse {
    (
        StatusCode::OK,
        format!("OK mealstomany v{}\n", env!("CARGO_PKG_VERSION")),
    )
}

async fn index(State(state): State<Shared>, Query(p): Query<Params>) -> Response {
    let (listings, completed, total_meals) = {
        let conn = lock_db(&state);
        match (load_listings(&conn), load_completed(&conn)) {
            (Ok(l), Ok(c)) => {
                let total = impact_total_meals(&conn);
                (l, c, total)
            }
            (Err(e), _) | (_, Err(e)) => {
                tracing::error!(error = %e, "failed to load home page data");
                return db_error_response();
            }
        }
    };

    let sel_ngo = p
        .ngo
        .and_then(ngo_opt)
        .unwrap_or(&NGOS[0]);
    let sel_donor = p
        .donor
        .and_then(donor_opt)
        .unwrap_or(&DONORS[0]);
    let sel_donor_id = sel_donor.id;

    let kg = total_meals as f64 * 0.4;

    let msg_html = match p.msg.as_deref() {
        Some("listed") => "<div class=\"msg msg-ok\">✅ Your surplus is listed. Nearby NGOs can now claim it.</div>".to_string(),
        Some("claimed") => "<div class=\"msg msg-ok\">✅ Claimed! Show the pickup code to the donor at handover.</div>".to_string(),
        Some("confirmed") => "<div class=\"msg msg-ok\">✅ Pickup confirmed — meals added to the impact counter. Thank you!</div>".to_string(),
        Some("badcode") => "<div class=\"msg msg-err\">❌ That code doesn't match. Check the code the NGO shows and try again.</div>".to_string(),
        Some("locked") => "<div class=\"msg msg-err\">🔒 This listing is locked after too many wrong code attempts. Further confirmations are rejected — please contact the NGO directly to sort out the handover.</div>".to_string(),
        Some("taken") => "<div class=\"msg msg-err\">❌ That listing was just claimed by someone else.</div>".to_string(),
        _ => String::new(),
    };

    // NGO picker
    let mut ngo_picker = String::new();
    for n in NGOS {
        let on = if n.id == sel_ngo.id { " class=\"on\"" } else { "" };
        ngo_picker.push_str(&format!(
            "<a href=\"/?ngo={}&donor={}\"{}>{}</a>",
            n.id, sel_donor_id, on, esc(n.name)
        ));
    }

    // Listing cards sorted by match score for the selected NGO
    let mut visible: Vec<&Listing> = listings
        .iter()
        .filter(|l| l.status != ListingStatus::Completed)
        .collect();
    visible.sort_by(|a, b| {
        match_score(sel_ngo, a)
            .partial_cmp(&match_score(sel_ngo, b))
            .unwrap_or(Ordering::Equal)
    });

    let mut cards = String::new();
    for l in visible {
        let Some(d) = donor_opt(l.donor_id) else { continue };
        let (Some(ngo_area), Some(donor_area)) = (AREAS.get(sel_ngo.area), AREAS.get(d.area)) else {
            continue;
        };
        let dist = haversine_km(ngo_area, donor_area);
        let fit = if l.servings <= sel_ngo.capacity {
            format!("Fits your {}-serving capacity", sel_ngo.capacity)
        } else {
            format!("Covers {} of your {} servings", sel_ngo.capacity, sel_ngo.capacity)
        };
        let action = match l.status {
            ListingStatus::Available => format!(
                "<form method=\"post\" action=\"/claim/{}\"><input type=\"hidden\" name=\"ngo_id\" value=\"{}\"><button class=\"btn btn-orange\" type=\"submit\">Claim this food</button></form>",
                l.id, sel_ngo.id
            ),
            ListingStatus::Claimed => {
                if l.claimed_ngo_id == Some(sel_ngo.id) {
                    let code = l.pickup_code.as_deref().unwrap_or("----");
                    format!(
                        "<span class=\"badge b-claimed\">Claimed by you</span><div class=\"meta\">Pickup code<br><span class=\"code\">{}</span></div>",
                        esc(code)
                    )
                } else {
                    let claimer = l
                        .claimed_ngo_id
                        .and_then(ngo_opt)
                        .map(|n| n.name)
                        .unwrap_or("another NGO");
                    format!(
                        "<span class=\"badge b-claimed\">Claimed by {}</span>",
                        esc(claimer)
                    )
                }
            }
            ListingStatus::Completed => String::new(),
        };
        cards.push_str(&format!(
            "<div class=\"card\"><h3>{}</h3><div class=\"meta\">{} · {}<br>Serves <b>{}</b> · Pickup: {}<br>{} — {:.1} km from {}</div><span class=\"badge b-dist\">{:.1} km away</span><span class=\"badge b-fit\">{}</span>{}</div>",
            esc(&l.item),
            esc(d.name),
            esc(AREAS[d.area].name),
            l.servings,
            esc(&l.window),
            esc(AREAS[d.area].name),
            dist,
            esc(AREAS[sel_ngo.area].name),
            dist,
            fit,
            action
        ));
    }
    if cards.is_empty() {
        cards = "<p class=\"sub\">No live listings right now — check back at closing time.</p>".to_string();
    }

    // Donor picker + pending pickups for selected donor
    let mut donor_picker = String::new();
    for d in DONORS {
        let on = if d.id == sel_donor_id { " class=\"on\"" } else { "" };
        donor_picker.push_str(&format!(
            "<a href=\"/?ngo={}&donor={}\"{}>{}</a>",
            sel_ngo.id, d.id, on, esc(d.name)
        ));
    }
    let mut pickups = String::new();
    for l in listings.iter().filter(|l| l.donor_id == sel_donor_id) {
        if l.status == ListingStatus::Claimed {
            let claimer = l
                .claimed_ngo_id
                .and_then(ngo_opt)
                .map(|n| n.name)
                .unwrap_or("an NGO");
            if l.locked {
                pickups.push_str(&format!(
                    "<div class=\"card\"><h3>{}</h3><div class=\"meta\">Serves {} · Claimed by {}<br>🔒 <b>Locked</b> after too many wrong code attempts — confirmations are no longer accepted for this listing.</div></div>",
                    esc(&l.item),
                    l.servings,
                    esc(claimer)
                ));
            } else {
                pickups.push_str(&format!(
                    "<div class=\"card\"><h3>{}</h3><div class=\"meta\">Serves {} · Claimed by {}<br>Enter the 4-digit code the NGO shows you, then confirm.</div><form class=\"inline-form\" method=\"post\" action=\"/confirm/{}\"><input name=\"code\" inputmode=\"numeric\" maxlength=\"4\" placeholder=\"Code\" required><button class=\"btn btn-green\" type=\"submit\">Confirm handover</button></form></div>",
                    esc(&l.item),
                    l.servings,
                    esc(claimer),
                    l.id
                ));
            }
        }
    }
    if pickups.is_empty() {
        pickups = "<p class=\"sub\">No pickups waiting for this donor right now.</p>".to_string();
    }

    // Donor options for the listing form
    let mut donor_options = String::new();
    for d in DONORS {
        donor_options.push_str(&format!(
            "<option value=\"{}\">{} — {} ({})</option>",
            d.id,
            esc(d.name),
            esc(d.kind),
            esc(AREAS[d.area].name)
        ));
    }

    // Completed log
    let mut done_rows = String::new();
    for c in completed.iter().rev() {
        done_rows.push_str(&format!(
            "<div>🍲 <b>{}</b> — {} servings · {} → {} · {}</div>",
            esc(&c.item),
            c.servings,
            esc(&c.donor),
            esc(&c.ngo),
            esc(&c.when)
        ));
    }

    Html(format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>MealsToMany — surplus food, routed to people who need it</title>
<link rel="icon" type="image/jpeg" href="/logo.jpg"><style>{CSS}</style></head>
<body>
<header><div class="wrap"><div class="brand"><img class="logo-img" src="/logo.jpg" alt="MealsToMany logo">
<div><div class="logo">Meals<span>To</span>Many</div>
<div class="tag">Rescued food · Feeds many · Reduce wastage — closing-time surplus from Chennai's kitchens, matched to nearby shelters the same evening, not the bin.</div></div></div></div></header>
<div class="impact">
<div class="stat"><b>{meals}</b><small>meals diverted this week</small></div>
<div class="stat"><b>{kg:.0} kg</b><small>food waste avoided</small></div>
<div class="stat"><b>{donors}</b><small>donors · {ngos} NGOs live</small></div>
</div>
<main class="wrap">
{msg}
<section><h2>🍽️ For NGOs &amp; shelters — live surplus near you</h2>
<p class="sub">Viewing as an NGO in <b>{ngo_area}</b> (capacity {cap} servings/pickup). Listings are sorted by distance and how well they fit your capacity. First claim wins.</p>
<div class="picker">{ngo_picker}</div>
<div class="grid">{cards}</div></section>

<section><h2>🧑‍🍳 For donors — list surplus in under a minute</h2>
<p class="sub">Bakery, hotel, mess or supermarket? Tell us what is left at closing time and a nearby NGO will claim it.</p>
<form class="panel" method="post" action="/listings">
<label>Your business</label><select name="donor_id">{donor_options}</select>
<label>What food is left?</label><input name="item" placeholder="e.g. Vegetable pulao" required>
<label>How many servings?</label><input name="servings" type="number" min="1" max="10000" placeholder="e.g. 40" required>
<label>Pickup window</label><select name="window">
<option>Today 7:30–8:30 PM</option><option>Today 8:00–9:00 PM</option>
<option>Today 8:30–9:30 PM</option><option>Today 9:00–10:00 PM</option>
<option>Today 9:30–10:30 PM</option></select>
<button class="btn btn-orange" type="submit">List this food</button></form></section>

<section><h2>🤝 Donor pickups — confirm handover</h2>
<p class="sub">When the NGO arrives, they show a 4-digit code. Enter it here to close the listing and log the meals.</p>
<div class="picker">{donor_picker}</div>
<div class="grid">{pickups}</div></section>

<section><h2>📈 Recently diverted</h2><div class="done-list">{done_rows}</div></section>
</main>
<footer>MealsToMany · Built for Arbiter Hacks V1 (Theme: Rethinking Waste) · Demo data — Chennai, India</footer>
</body></html>"#,
        CSS = CSS,
        meals = total_meals,
        kg = kg,
        donors = DONORS.len(),
        ngos = NGOS.len(),
        msg = msg_html,
        ngo_area = esc(AREAS[sel_ngo.area].name),
        cap = sel_ngo.capacity,
        ngo_picker = ngo_picker,
        cards = cards,
        donor_options = donor_options,
        donor_picker = donor_picker,
        pickups = pickups,
        done_rows = done_rows
    ))
    .into_response()
}

#[derive(Deserialize)]
struct NewListing {
    donor_id: i64,
    item: String,
    servings: u32,
    window: String,
}

fn validate_new_listing(f: &NewListing) -> Result<(String, String), String> {
    if donor_opt(f.donor_id).is_none() {
        return Err("Please choose a valid donor business.".to_string());
    }
    let item = f.item.trim().to_string();
    if item.is_empty() {
        return Err("Please say what food is left — the item field can't be empty.".to_string());
    }
    if item.chars().count() > 200 {
        return Err("That item description is too long (200 characters max).".to_string());
    }
    if f.servings == 0 || f.servings > MAX_SERVINGS {
        return Err(format!(
            "Servings must be between 1 and {MAX_SERVINGS}."
        ));
    }
    let window = f.window.trim().to_string();
    if window.is_empty() {
        return Err("Please provide a pickup window.".to_string());
    }
    if window.chars().count() > 120 {
        return Err("That pickup window is too long (120 characters max).".to_string());
    }
    Ok((item, window))
}

async fn create_listing(State(state): State<Shared>, Form(f): Form<NewListing>) -> Response {
    let (item, window) = match validate_new_listing(&f) {
        Ok(v) => v,
        Err(msg) => {
            return error_page(StatusCode::BAD_REQUEST, "That listing doesn't look right", &msg);
        }
    };
    let conn = lock_db(&state);
    match conn.execute(
        "INSERT INTO listings (donor_id, item, servings, pickup_window, status) VALUES (?1, ?2, ?3, ?4, 'available')",
        params![f.donor_id, item, f.servings, window],
    ) {
        Ok(_) => {
            tracing::info!(donor_id = f.donor_id, servings = f.servings, "new listing created");
            Redirect::to("/?msg=listed#donate").into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "failed to insert listing");
            db_error_response()
        }
    }
}

#[derive(Deserialize)]
struct ClaimForm {
    ngo_id: i64,
}

async fn claim(
    State(state): State<Shared>,
    Path(id): Path<i64>,
    Form(f): Form<ClaimForm>,
) -> Response {
    if ngo_opt(f.ngo_id).is_none() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Unknown NGO",
            "Please pick one of the listed NGOs and try the claim again.",
        );
    }
    let conn = lock_db(&state);
    match claim_listing(&conn, id, f.ngo_id) {
        ClaimOutcome::Claimed { .. } => {
            tracing::info!(listing_id = id, ngo_id = f.ngo_id, "listing claimed");
            Redirect::to(&format!("/?ngo={}&msg=claimed", f.ngo_id)).into_response()
        }
        ClaimOutcome::Taken => {
            Redirect::to(&format!("/?ngo={}&msg=taken", f.ngo_id)).into_response()
        }
        ClaimOutcome::NotFound => error_page(
            StatusCode::NOT_FOUND,
            "Listing not found",
            "That food listing doesn't exist — it may have been removed.",
        ),
    }
}

#[derive(Deserialize)]
struct ConfirmForm {
    code: String,
}

async fn confirm(
    State(state): State<Shared>,
    Path(id): Path<i64>,
    Form(f): Form<ConfirmForm>,
) -> Response {
    if f.code.trim().is_empty() {
        return error_page(
            StatusCode::BAD_REQUEST,
            "No code entered",
            "Enter the 4-digit pickup code the NGO shows you, then confirm.",
        );
    }
    let conn = lock_db(&state);
    // Look up the donor first so redirects land on the right donor view.
    let donor_id: i64 = conn
        .query_row("SELECT donor_id FROM listings WHERE id = ?1", params![id], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
        .unwrap_or(1);
    match confirm_pickup(&conn, id, &f.code) {
        ConfirmOutcome::Confirmed => {
            tracing::info!(listing_id = id, "pickup confirmed");
            Redirect::to(&format!("/?donor={}&msg=confirmed", donor_id)).into_response()
        }
        ConfirmOutcome::WrongCode { attempts, locked } => {
            tracing::warn!(listing_id = id, attempts, locked, "wrong pickup code");
            let msg = if locked { "locked" } else { "badcode" };
            Redirect::to(&format!("/?donor={}&msg={}", donor_id, msg)).into_response()
        }
        ConfirmOutcome::Locked => {
            tracing::warn!(listing_id = id, "confirm attempted on locked listing");
            Redirect::to(&format!("/?donor={}&msg=locked", donor_id)).into_response()
        }
        ConfirmOutcome::NotClaimed => error_page(
            StatusCode::BAD_REQUEST,
            "Listing isn't awaiting pickup",
            "That listing hasn't been claimed yet, or its pickup was already confirmed.",
        ),
        ConfirmOutcome::NotFound => error_page(
            StatusCode::NOT_FOUND,
            "Listing not found",
            "That food listing doesn't exist — it may have been removed.",
        ),
    }
}

// ---------- App wiring ----------

async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}

fn build_app(state: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/logo.jpg", get(logo))
        .route("/favicon.ico", get(logo))
        .route("/listings", post(create_listing))
        .route("/claim/:id", post(claim))
        .route("/confirm/:id", post(confirm))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %e, "failed to listen for Ctrl-C");
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "failed to listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => { tracing::info!("Ctrl-C received, shutting down"); }
        _ = terminate => { tracing::info!("SIGTERM received, shutting down"); }
    }
}

#[tokio::main]
async fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("RUST_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| {
            tracing::warn!("PORT unset or invalid, defaulting to 3000");
            3000
        });
    let db_path = std::env::var("DATABASE_PATH")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| "./mealstomany.db".to_string());

    let state = match open_state(&db_path) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("{e}");
            eprintln!("fatal: {e}");
            std::process::exit(1);
        }
    };
    let app = build_app(state);
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, port, "failed to bind");
            eprintln!("fatal: cannot bind port {port}: {e}");
            std::process::exit(1);
        }
    };
    tracing::info!(port, db_path = %db_path, version = env!("CARGO_PKG_VERSION"), "MealsToMany listening");
    println!("MealsToMany listening on http://0.0.0.0:{}", port);
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!(error = %e, "server error");
        std::process::exit(1);
    }
    tracing::info!("shutdown complete");
}

// ---------- Tests ----------

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        // In-memory SQLite per test: fast and never touches the real DB file.
        let conn = Connection::open_in_memory().expect("open in-memory db");
        init_db(&conn).expect("init db");
        conn
    }

    fn wrong_code_for(actual: &str) -> &'static str {
        if actual == "0000" { "9999" } else { "0000" }
    }

    fn listing_status(conn: &Connection, id: i64) -> String {
        conn.query_row("SELECT status FROM listings WHERE id = ?1", params![id], |r| r.get(0))
            .expect("listing exists")
    }

    #[test]
    fn claim_flow_issues_a_code() {
        let conn = test_conn();
        let outcome = claim_listing(&conn, 1, 1);
        let ClaimOutcome::Claimed { code } = outcome else {
            panic!("expected Claimed, got {outcome:?}");
        };
        assert_eq!(code.len(), 4, "pickup code should be 4 digits");
        assert!(code.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(listing_status(&conn, 1), "claimed");
        let stored: Option<String> = conn
            .query_row("SELECT pickup_code FROM listings WHERE id = 1", [], |r| r.get(0))
            .expect("read stored code");
        assert_eq!(stored.as_deref(), Some(code.as_str()));
        // Second claim by someone else is refused.
        assert_eq!(claim_listing(&conn, 1, 2), ClaimOutcome::Taken);
        // Missing listing is a clean NotFound, not a panic.
        assert_eq!(claim_listing(&conn, 9999, 1), ClaimOutcome::NotFound);
    }

    #[test]
    fn wrong_code_is_rejected() {
        let conn = test_conn();
        let ClaimOutcome::Claimed { code } = claim_listing(&conn, 2, 1) else {
            panic!("claim failed");
        };
        let outcome = confirm_pickup(&conn, 2, wrong_code_for(&code));
        assert_eq!(outcome, ConfirmOutcome::WrongCode { attempts: 1, locked: false });
        assert_eq!(listing_status(&conn, 2), "claimed", "listing must stay claimed");
    }

    #[test]
    fn correct_code_confirms_pickup() {
        let conn = test_conn();
        let ClaimOutcome::Claimed { code } = claim_listing(&conn, 3, 2) else {
            panic!("claim failed");
        };
        assert_eq!(confirm_pickup(&conn, 3, &code), ConfirmOutcome::Confirmed);
        assert_eq!(listing_status(&conn, 3), "completed");
        let logged: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM completed_pickups WHERE listing_id = 3",
                [],
                |r| r.get(0),
            )
            .expect("count completed");
        assert_eq!(logged, 1);
        // Confirming again is a clean refusal.
        assert_eq!(confirm_pickup(&conn, 3, &code), ConfirmOutcome::NotClaimed);
    }

    #[test]
    fn impact_counter_increments_by_listing_servings() {
        let conn = test_conn();
        let before = impact_total_meals(&conn);
        assert_eq!(before, 412, "seeded week of pickups totals 412 meals");
        // Listing 1 serves 40.
        let ClaimOutcome::Claimed { code } = claim_listing(&conn, 1, 1) else {
            panic!("claim failed");
        };
        assert_eq!(confirm_pickup(&conn, 1, &code), ConfirmOutcome::Confirmed);
        assert_eq!(impact_total_meals(&conn), before + 40);
    }

    #[test]
    fn lockout_after_five_wrong_attempts() {
        let conn = test_conn();
        let ClaimOutcome::Claimed { code } = claim_listing(&conn, 4, 1) else {
            panic!("claim failed");
        };
        let wrong = wrong_code_for(&code);
        for i in 1..MAX_FAILED_CODE_ATTEMPTS {
            let outcome = confirm_pickup(&conn, 4, wrong);
            assert_eq!(
                outcome,
                ConfirmOutcome::WrongCode { attempts: i, locked: false },
                "attempt {i} should not lock yet"
            );
        }
        let fifth = confirm_pickup(&conn, 4, wrong);
        assert_eq!(
            fifth,
            ConfirmOutcome::WrongCode { attempts: MAX_FAILED_CODE_ATTEMPTS, locked: true },
            "5th wrong attempt must lock the listing"
        );
        // The attempt count and lock are persisted.
        let (attempts, locked): (i64, i64) = conn
            .query_row(
                "SELECT failed_attempts, locked FROM listings WHERE id = 4",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read lock state");
        assert_eq!(attempts, MAX_FAILED_CODE_ATTEMPTS);
        assert_eq!(locked, 1);
        // Even the correct code is now rejected.
        assert_eq!(confirm_pickup(&conn, 4, &code), ConfirmOutcome::Locked);
        assert_eq!(listing_status(&conn, 4), "claimed", "locked listing must not complete");
    }

    #[test]
    fn validation_rejects_bad_listings() {
        let bad_servings = NewListing {
            donor_id: 1,
            item: "Pulao".into(),
            servings: 0,
            window: "Today 8:00–9:00 PM".into(),
        };
        assert!(validate_new_listing(&bad_servings).is_err());
        let too_many = NewListing { servings: MAX_SERVINGS + 1, ..NewListing {
            donor_id: 1,
            item: "Pulao".into(),
            servings: 0,
            window: "Today 8:00–9:00 PM".into(),
        } };
        assert!(validate_new_listing(&too_many).is_err());
        let empty_item = NewListing {
            donor_id: 1,
            item: "   ".into(),
            servings: 10,
            window: "Today 8:00–9:00 PM".into(),
        };
        assert!(validate_new_listing(&empty_item).is_err());
        let empty_window = NewListing {
            donor_id: 1,
            item: "Pulao".into(),
            servings: 10,
            window: " ".into(),
        };
        assert!(validate_new_listing(&empty_window).is_err());
        let bad_donor = NewListing {
            donor_id: 999,
            item: "Pulao".into(),
            servings: 10,
            window: "Today 8:00–9:00 PM".into(),
        };
        assert!(validate_new_listing(&bad_donor).is_err());
    }
}
