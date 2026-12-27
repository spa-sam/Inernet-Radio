// db.js — Repository / persistence layer
// Single source of truth for all database and localStorage reads/writes.
// Exports a live `db` binding so importers always see the current connection.

import { EQ_BANDS } from './constants.js';

// Property names that must never become a settings key: assigning one to a plain
// object would rewrite its prototype.
const UNSAFE_SETTING_KEYS = new Set(['__proto__', 'constructor', 'prototype']);

// Bulky, regenerable data (source catalogues, negative favicon cache) lives in
// its own `caches` table rather than in `settings`. Settings are all read at
// startup, so keeping multi-megabyte catalogues there meant parsing them on
// every launch even when the owning source was disabled. These keys are
// skipped by the settings loader and fetched on demand via loadCache().
export const CACHE_KEYS = ['somaCache', 'm3uIndex', 'm3uGenres', 'faviconFailed'];

// Live SQLite connection. Set by openDatabase(); importers read the live binding.
export let db = null;

// ------------------------------------------------------------------
// Reorder a station list to match a saved array of stationuuids.
// Items not present in the order array keep their position and are
// appended at the end so newly added stations always appear.
// ------------------------------------------------------------------
export function applySavedOrder(list, order) {
    if (!Array.isArray(order) || order.length === 0) return list;
    const pos = new Map(order.map((id, i) => [id, i]));
    return list.slice().sort((a, b) => {
        const pa = pos.has(a.stationuuid) ? pos.get(a.stationuuid) : Number.MAX_SAFE_INTEGER;
        const pb = pos.has(b.stationuuid) ? pos.get(b.stationuuid) : Number.MAX_SAFE_INTEGER;
        return pa - pb;
    });
}

// Sort the entries of `list` named in `ids` into that order, in place. Entries
// that are not named (hidden, so not on screen) keep their position.
export function reorderVisible(list, ids) {
    const pos = new Map(ids.map((id, i) => [id, i]));
    const moved = list
        .filter((s) => pos.has(s.stationuuid))
        .sort((a, b) => pos.get(a.stationuuid) - pos.get(b.stationuuid));
    let next = 0;
    list.forEach((s, i) => {
        if (pos.has(s.stationuuid)) list[i] = moved[next++];
    });
}

// ------------------------------------------------------------------
// Open the SQLite database and ensure all tables exist.
// Returns true on success, false if the SQL plugin is unavailable.
// ------------------------------------------------------------------
export async function openDatabase(hasTauriApi) {
    if (!hasTauriApi) return false;
    try {
        let Database;
        if (window.__TAURI_PLUGIN_SQL__) {
            Database = window.__TAURI_PLUGIN_SQL__.default || window.__TAURI_PLUGIN_SQL__;
        } else if (window.__TAURI__?.sql) {
            Database = window.__TAURI__.sql.default || window.__TAURI__.sql.Database || window.__TAURI__.sql;
        }
        if (!Database) {
            console.warn('SQL plugin not available, using localStorage fallback');
            return false;
        }
        console.log('Loading database...');
        db = await Database.load('sqlite:radio.db');
        console.log('Database loaded');
        await createTables();
        return true;
    } catch (e) {
        console.error('Database init error:', e);
        return false;
    }
}

async function createTables() {
    await db.execute(`
        CREATE TABLE IF NOT EXISTS favorites (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            stationuuid TEXT UNIQUE NOT NULL,
            name TEXT,
            url TEXT,
            url_resolved TEXT,
            favicon TEXT,
            country TEXT,
            codec TEXT,
            bitrate INTEGER,
            tags TEXT,
            data TEXT
        )
    `);
    await db.execute(`
        CREATE TABLE IF NOT EXISTS custom_stations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            stationuuid TEXT UNIQUE NOT NULL,
            name TEXT,
            url TEXT,
            genre TEXT,
            data TEXT
        )
    `);
    await db.execute(`
        CREATE TABLE IF NOT EXISTS blacklist (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            stationuuid TEXT UNIQUE NOT NULL,
            name TEXT
        )
    `);
    await db.execute(`
        CREATE TABLE IF NOT EXISTS recently_played (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            stationuuid TEXT UNIQUE NOT NULL,
            name TEXT,
            url TEXT,
            favicon TEXT,
            timestamp INTEGER,
            data TEXT
        )
    `);
    await addRecentDataColumn();
    await db.execute(`
        CREATE TABLE IF NOT EXISTS track_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT,
            station_name TEXT,
            favicon TEXT,
            timestamp INTEGER
        )
    `);
    await db.execute(`
        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT
        )
    `);
    await db.execute(`
        CREATE TABLE IF NOT EXISTS caches (
            key TEXT PRIMARY KEY,
            value TEXT
        )
    `);
    await migrateCachesOutOfSettings();
}

// One-off migration for databases whose `recently_played` table has no `data`
// column (the full station as JSON). Older app versions ignore the column.
async function addRecentDataColumn() {
    try {
        const columns = await db.select("SELECT name FROM pragma_table_info('recently_played')");
        if (!columns.some(c => c.name === 'data')) {
            await db.execute('ALTER TABLE recently_played ADD COLUMN data TEXT');
        }
    } catch (e) {
        console.error('Recently played migration error:', e);
    }
}

// A recently played station from its table row. Rows written before the `data`
// column existed (or with unreadable data) only have the basic fields.
export function recentFromRow(row) {
    let station = null;
    try { station = JSON.parse(row.data || 'null'); } catch (_) { /* basic fields only */ }
    return {
        country: '',
        ...(station && typeof station === 'object' ? station : {}),
        stationuuid: row.stationuuid,
        name: row.name,
        url: row.url,
        favicon: row.favicon
    };
}

// Fill the empty fields of a station from a fuller copy of it in `known`.
// Repairs stations that were stored without their stream details.
export function fillStationDetails(station, known) {
    const full = station && known.find(s => s.stationuuid === station.stationuuid);
    if (!full) return station;
    const out = { ...full };
    for (const [key, value] of Object.entries(station)) {
        if (value !== '' && value !== null && value !== undefined) out[key] = value;
    }
    return out;
}

// One-off migration for databases written before the `caches` table existed:
// move the bulky cache rows out of `settings` so they stop being loaded (and
// JSON-parsed) on every startup. A no-op once the settings rows are gone.
async function migrateCachesOutOfSettings() {
    const placeholders = CACHE_KEYS.map((_, i) => `$${i + 1}`).join(', ');
    try {
        await db.execute(
            `INSERT OR REPLACE INTO caches (key, value)
             SELECT key, value FROM settings WHERE key IN (${placeholders})`,
            CACHE_KEYS
        );
        await db.execute(
            `DELETE FROM settings WHERE key IN (${placeholders})`,
            CACHE_KEYS
        );
    } catch (e) {
        console.error('Cache migration error:', e);
    }
}

// ------------------------------------------------------------------
// Load all persisted data from SQLite.
// Returns a plain data object; the caller assigns to its own state.
// ------------------------------------------------------------------
export async function loadAllDataFromDb() {
    const result = {
        favorites: [],
        customStations: [],
        blacklist: [],
        recentlyPlayed: [],
        trackHistory: [],
        settings: {},
        lastStation: null
    };

    try {
        const favRows = await db.select('SELECT * FROM favorites');
        result.favorites = favRows.map(row => {
            const station = row.data ? JSON.parse(row.data) : {};
            return { ...station, stationuuid: row.stationuuid, name: row.name, url: row.url, favicon: row.favicon };
        });

        const customRows = await db.select('SELECT * FROM custom_stations');
        result.customStations = customRows.map(row => {
            const station = row.data ? JSON.parse(row.data) : {};
            return { ...station, stationuuid: row.stationuuid, name: row.name, url: row.url, genre: row.genre };
        });

        const blackRows = await db.select('SELECT * FROM blacklist');
        result.blacklist = blackRows.map(row => ({ stationuuid: row.stationuuid, name: row.name }));

        const recentRows = await db.select(
            'SELECT * FROM recently_played ORDER BY timestamp DESC LIMIT 10'
        );
        const known = [...result.favorites, ...result.customStations];
        result.recentlyPlayed = recentRows.map(row => fillStationDetails(recentFromRow(row), known));

        const historyRows = await db.select(
            'SELECT * FROM track_history ORDER BY timestamp DESC LIMIT 50'
        );
        result.trackHistory = historyRows.map(row => ({
            title: row.title,
            stationName: row.station_name,
            favicon: row.favicon,
            timestamp: row.timestamp
        }));

        // Settings are stored as TEXT. Values written by saveSetting are either
        // String(scalar) ("true", "0.5", "bars", "#ff5a36") or JSON for
        // objects/arrays. Parse generically: JSON.parse recovers booleans,
        // numbers, arrays and objects, while plain strings (e.g. a hex colour)
        // fail to parse and are kept verbatim. New keys load automatically.
        const settingsRows = await db.select('SELECT * FROM settings');
        settingsRows.forEach(row => {
            let value = row.value;
            try { value = JSON.parse(row.value); } catch (_) { /* keep raw string */ }

            if (row.key === 'lastStation') {
                result.lastStation = value && typeof value === 'object' ? fillStationDetails(value, known) : null;
            } else if (row.key === 'eqGains') {
                // Guard against a malformed array breaking the equalizer UI.
                // The length must track EQ_BANDS: a stale hard-coded count here
                // silently discarded every saved curve when the band set grew.
                if (Array.isArray(value) && value.length === EQ_BANDS.length) {
                    result.settings.eqGains = value;
                }
            } else if (!CACHE_KEYS.includes(row.key) && !UNSAFE_SETTING_KEYS.has(row.key)) {
                result.settings[row.key] = value;
            }
        });
    } catch (e) {
        console.error('Load data error:', e);
    }

    return result;
}

// ------------------------------------------------------------------
// Load all persisted data from localStorage (fallback path).
// ------------------------------------------------------------------
export function loadAllDataFromStorage() {
    const result = {
        favorites: [],
        customStations: [],
        blacklist: [],
        recentlyPlayed: [],
        trackHistory: [],
        settings: {},
        lastStation: null
    };
    try {
        result.favorites = JSON.parse(localStorage.getItem('favorites') || '[]');
        result.customStations = JSON.parse(localStorage.getItem('customStations') || '[]');
        result.blacklist = JSON.parse(localStorage.getItem('blacklist') || '[]');
        result.recentlyPlayed = JSON.parse(localStorage.getItem('recentlyPlayed') || '[]');
        result.trackHistory = JSON.parse(localStorage.getItem('trackHistory') || '[]');
        result.lastStation = JSON.parse(localStorage.getItem('lastStation') || 'null');
        result.settings = JSON.parse(localStorage.getItem('settings') || '{}');
        // Caches have their own storage keys here too; drop any legacy copies
        // that older builds folded into the settings blob.
        for (const key of CACHE_KEYS) delete result.settings[key];
        if (!Array.isArray(result.settings.eqGains) ||
            result.settings.eqGains.length !== EQ_BANDS.length) {
            delete result.settings.eqGains;
        }
    } catch (e) {
        console.error('localStorage load error:', e);
    }
    return result;
}

// ------------------------------------------------------------------
// Cache accessors (`caches` table, or a per-key localStorage entry in
// the fallback path). Callers load a cache the first time they need it
// rather than paying for it on every startup.
// ------------------------------------------------------------------
export async function loadCache(key) {
    if (db) {
        try {
            const rows = await db.select('SELECT value FROM caches WHERE key = $1', [key]);
            if (rows.length === 0) return null;
            return JSON.parse(rows[0].value);
        } catch (e) {
            console.error('Load cache error:', e);
            return null;
        }
    }
    try {
        const raw = localStorage.getItem('cache:' + key);
        if (raw !== null) return JSON.parse(raw);
        // Legacy location: the settings blob written by older builds.
        const legacy = JSON.parse(localStorage.getItem('settings') || '{}');
        return legacy[key] ?? null;
    } catch (e) {
        console.error('Load cache error:', e);
        return null;
    }
}

export async function saveCache(key, value) {
    if (db) {
        await execDb(
            'INSERT OR REPLACE INTO caches (key, value) VALUES ($1, $2)',
            [key, JSON.stringify(value)],
            'Save cache'
        );
        return;
    }
    try {
        localStorage.setItem('cache:' + key, JSON.stringify(value));
    } catch (e) {
        console.error('localStorage cache save error:', e);
    }
}

// ------------------------------------------------------------------
// Persist a single setting. SQLite is the source of truth; when it is
// open the value is written there only. localStorage is used solely as a
// fallback when no database is available. The `db` live binding is read
// at call time, so this works whether the DB was opened before or after
// this module was imported.
// ------------------------------------------------------------------
export async function saveSetting(key, value) {
    if (db) {
        try {
            await db.execute(
                'INSERT OR REPLACE INTO settings (key, value) VALUES ($1, $2)',
                [key, typeof value === 'object' ? JSON.stringify(value) : String(value)]
            );
        } catch (e) {
            console.error('Save setting error:', e);
        }
        return;
    }

    // Fallback path: no database, mirror into localStorage.
    try {
        if (key === 'lastStation') {
            localStorage.setItem('lastStation', JSON.stringify(value));
        } else {
            const savedSettings = JSON.parse(localStorage.getItem('settings') || '{}');
            savedSettings[key] = value;
            localStorage.setItem('settings', JSON.stringify(savedSettings));
        }
    } catch (e) {
        console.error('localStorage save error:', e);
    }
}

// ==================================================================
// Repository layer.
// All collection mutations are persisted here so callers never touch
// localStorage or SQL directly. SQLite is the single source of truth;
// localStorage is written only as a fallback when no database is open
// (e.g. running in a plain browser without the Tauri SQL plugin).
// ==================================================================

// Write a JSON snapshot of a collection to localStorage. No-op when a
// database is open — SQLite then owns the data and a stale localStorage
// mirror would only risk diverging.
function writeLocal(key, value) {
    if (db) return;
    try {
        localStorage.setItem(key, JSON.stringify(value));
    } catch (e) {
        console.error('localStorage save error:', e);
    }
}

// Run a SQLite statement, ignoring it when no DB is open. Errors are logged
// with `label` so callers stay terse.
async function execDb(sql, params, label) {
    if (!db) return;
    try {
        await db.execute(sql, params);
    } catch (e) {
        console.error(label + ' error:', e);
    }
}

const FAVORITE_COLUMNS =
    'INSERT OR REPLACE INTO favorites (stationuuid, name, url, url_resolved, favicon, country, data) VALUES ($1, $2, $3, $4, $5, $6, $7)';

function favoriteRow(station) {
    return [
        station.stationuuid, station.name, station.url, station.url_resolved || '',
        station.favicon || '', station.country || '', JSON.stringify(station)
    ];
}

const CUSTOM_INSERT =
    'INSERT OR REPLACE INTO custom_stations (stationuuid, name, url, genre, data) VALUES ($1, $2, $3, $4, $5)';

function customRow(station, genre) {
    return [station.stationuuid, station.name, station.url, genre ?? (station.genre || ''), JSON.stringify(station)];
}

// --- Favorites -----------------------------------------------------
export async function saveFavorite(station, favorites) {
    writeLocal('favorites', favorites);
    await execDb(FAVORITE_COLUMNS, favoriteRow(station), 'Save favorite');
}

export async function deleteFavorite(stationuuid, favorites) {
    writeLocal('favorites', favorites);
    await execDb('DELETE FROM favorites WHERE stationuuid = $1', [stationuuid], 'Delete favorite');
}

export async function saveFavoritesBatch(newStations, favorites) {
    writeLocal('favorites', favorites);
    for (const station of newStations) {
        await execDb(FAVORITE_COLUMNS, favoriteRow(station), 'Import favorite');
    }
}

// --- Blacklist -----------------------------------------------------
export async function saveBlacklist(station, blacklist) {
    writeLocal('blacklist', blacklist);
    await execDb(
        'INSERT OR REPLACE INTO blacklist (stationuuid, name) VALUES ($1, $2)',
        [station.stationuuid, station.name],
        'Save blacklist'
    );
}

export async function deleteFromBlacklist(stationuuid, blacklist) {
    writeLocal('blacklist', blacklist);
    await execDb('DELETE FROM blacklist WHERE stationuuid = $1', [stationuuid], 'Delete from blacklist');
}

// --- Recently played ----------------------------------------------
export async function saveRecentlyPlayed(station, recentlyPlayed) {
    writeLocal('recentlyPlayed', recentlyPlayed);
    if (!db) return;
    await execDb('DELETE FROM recently_played WHERE stationuuid = $1', [station.stationuuid], 'Save recently played');
    await execDb(
        'INSERT INTO recently_played (stationuuid, name, url, favicon, timestamp, data) VALUES ($1, $2, $3, $4, $5, $6)',
        [station.stationuuid, station.name, station.url, station.favicon || '', Date.now(), JSON.stringify(station)],
        'Save recently played'
    );
}

// --- Track history -------------------------------------------------
export async function saveTrackHistoryEntry(entry, trackHistory) {
    writeLocal('trackHistory', trackHistory);
    if (!db) return;
    await execDb(
        'INSERT INTO track_history (title, station_name, favicon, timestamp) VALUES ($1, $2, $3, $4)',
        [entry.title, entry.stationName, entry.favicon, entry.timestamp],
        'Save track history'
    );
    // Keep only the newest 50 rows
    await execDb(
        'DELETE FROM track_history WHERE id NOT IN (SELECT id FROM track_history ORDER BY timestamp DESC LIMIT 50)',
        [],
        'Trim track history'
    );
}

export async function clearTrackHistoryStore() {
    writeLocal('trackHistory', []);
    await execDb('DELETE FROM track_history', [], 'Clear track history');
}

// --- Custom stations ----------------------------------------------
export async function saveCustomStation(station, customStations, genre) {
    writeLocal('customStations', customStations);
    await execDb(CUSTOM_INSERT, customRow(station, genre), 'Save custom station');
}

export async function deleteCustomStation(stationuuid, customStations) {
    writeLocal('customStations', customStations);
    await execDb('DELETE FROM custom_stations WHERE stationuuid = $1', [stationuuid], 'Delete custom station');
}

export async function updateCustomStation(station, customStations, genre) {
    writeLocal('customStations', customStations);
    await execDb(
        'UPDATE custom_stations SET name = $1, url = $2, genre = $3, data = $4 WHERE stationuuid = $5',
        [station.name, station.url, genre ?? (station.genre || ''), JSON.stringify(station), station.stationuuid],
        'Update custom station'
    );
}

export async function saveCustomBatch(newStations, customStations) {
    writeLocal('customStations', customStations);
    for (const station of newStations) {
        await execDb(CUSTOM_INSERT, customRow(station), 'Import custom station');
    }
}
