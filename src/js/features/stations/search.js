// Unified station search. Combines instant in-memory results from the enabled
// local sources (custom + cached SomaFM + cached M3U, via sources.js) with the
// paged Radio Browser catalogue, de-duplicated into a single list. Infinite
// scroll only pages the Radio Browser portion.

import { state, beginListView } from '../../core/state.js';
import { dom } from '../../core/dom.js';
import { STATIONS_PAGE_SIZE } from '../../core/constants.js';
import { apiFetch } from '../../services/api.js';
import { filterBlacklisted } from './blacklist.js';
import { renderStations } from './render.js';
import { localSearch, isSourceEnabled } from '../sources.js';
import { setActivePreset } from '../presets.js';
import { showEmpty, showLoading } from '../../core/placeholders.js';

// Stable key for de-duplicating the same stream coming from several sources.
function dedupKey(s) {
    return ((s.url_resolved || s.url || s.name || '') + '').trim().toLowerCase();
}

// Keep only stations not already shown (tracked in state.searchPage.seen).
function dedupe(stations) {
    const seen = state.searchPage.seen;
    const out = [];
    for (const s of stations) {
        const k = dedupKey(s);
        if (!k || seen.has(k)) continue;
        seen.add(k);
        out.push(s);
    }
    return out;
}

export async function searchStations(query, tag = '', append = false) {
    const tagVal = tag || (dom.filterTag ? dom.filterTag.value.trim() : '');
    const rbEnabled = isSourceEnabled('radioBrowser');

    if (!append) {
        showLoading(dom.stationsList, 'Searching…');
        // Highlight the matching genre chip when searching by tag; clear otherwise.
        setActivePreset(tagVal);
        const page = beginListView({
            active: true, view: 'search', query, tag: tagVal,
            loading: true, exhausted: !rbEnabled,
            seen: new Set()
        });

        // 1) Instant local results from the enabled in-memory sources.
        let local = [];
        try {
            local = await localSearch(query, tagVal);
        } catch (e) {
            console.warn('Local search failed:', e);
        }
        if (state.searchPage !== page) return; // superseded meanwhile
        local = dedupe(filterBlacklisted(local));
        state.currentStationsList = local;
        if (local.length) renderStations(local);
        else dom.stationsList.innerHTML = '';

        // 2) Radio Browser, paged and appended after the local results.
        if (rbEnabled) {
            await fetchRadioBrowserPage();
        } else if (local.length === 0) {
            showEmpty(dom.stationsList, 'No stations found');
        }
    } else {
        if (!state.searchPage.active || state.searchPage.loading || state.searchPage.exhausted) return;
        state.searchPage.loading = true;
        await fetchRadioBrowserPage();
    }
}

// Fetch the next Radio Browser page using the current searchPage state and the
// filter panel, then append the de-duplicated, un-blacklisted results.
async function fetchRadioBrowserPage() {
    const page = state.searchPage;
    const { query, tag: tagVal } = page;

    const countryVal = dom.filterCountry.value;
    const bitrateVal = dom.filterBitrate.value;
    const codecVal = dom.filterCodec.value;
    const languageVal = dom.filterLanguage ? dom.filterLanguage.value.trim() : '';
    // Sort field maps directly to the Radio Browser `order` param. Everything
    // except an A–Z name sort reads best in descending order.
    const orderVal = dom.filterOrder ? dom.filterOrder.value : 'clickcount';
    const reverse = orderVal !== 'name';

    let path = `/stations/search?limit=${STATIONS_PAGE_SIZE}&offset=${page.offset}&order=${orderVal}&reverse=${reverse}`;
    if (query) path += `&name=${encodeURIComponent(query)}`;
    if (tagVal) path += `&tag=${encodeURIComponent(tagVal)}`;
    if (countryVal) path += `&country=${encodeURIComponent(countryVal)}`;
    if (languageVal) path += `&language=${encodeURIComponent(languageVal)}`;
    if (bitrateVal && parseInt(bitrateVal) > 0) path += `&bitrateMin=${bitrateVal}`;
    if (codecVal) path += `&codec=${codecVal}`;

    try {
        const stations = await apiFetch(path);
        // A newer search or another view owns the list by now.
        if (state.searchPage !== page) return;
        page.loading = false;
        page.offset += stations.length;
        if (stations.length < STATIONS_PAGE_SIZE) page.exhausted = true;

        const fresh = dedupe(filterBlacklisted(stations));
        if (fresh.length) {
            state.currentStationsList = state.currentStationsList.concat(fresh);
            renderStations(fresh, dom.stationsList, true);
        }
        if (state.currentStationsList.length === 0) {
            showEmpty(dom.stationsList, 'No stations found');
        }
    } catch (error) {
        if (state.searchPage !== page) return;
        page.loading = false;
        console.error('Search error:', error);
        if (state.currentStationsList.length === 0) {
            showEmpty(dom.stationsList, 'Failed to load stations', {
                label: 'Retry',
                onClick: () => searchStations(page.query, page.tag)
            });
        }
    }
}

// Fetch the next page when the user scrolls near the bottom of the list.
export function loadMoreStations() {
    if (!state.searchPage.active || state.searchPage.loading || state.searchPage.exhausted) return;
    searchStations(state.searchPage.query, state.searchPage.tag, true);
}

export function clearActivePreset() {
    document.querySelectorAll('.preset-btn').forEach(btn => btn.classList.remove('active'));
}
