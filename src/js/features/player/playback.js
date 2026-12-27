// Core playback engine: HLS handling, station selection, play/stop with fade,
// next/prev navigation, custom-URL preview, the live timer, and the play button.

import { state } from '../../core/state.js';
import { dom } from '../../core/dom.js';
import { getFaviconFromUrl, formatTimer, isWebKit, isHlsStream } from '../../core/util.js';
import { applyLogo, resolveLogoSrc, cssUrl } from '../../core/favicon.js';
import { saveSetting } from '../../core/db.js';
import { apiFetch } from '../../services/api.js';
import {
    ensureAudioGraph, prepareAudioGraph,
    ensurePcmWorklet, connectPcmWorklet, disconnectPcmWorklet
} from '../../services/audio.js';
import { startVisualization, stopVisualization } from '../../services/visualizer.js';
import { addToRecentlyPlayed, updateCurrentStationInfo } from '../stations.js';
import { setStationName, updateMetadata, updateBrandStatus, updateInsecureBadge, toast } from '../../ui/ui.js';
import { getProxiedUrl, getProxyPcmUrl } from './proxy.js';
import { playMse, canUseMse, stopMse } from './mse.js';
import { fadeTo, targetVolume, cancelFade } from './volume.js';
import { setConnectionState, scheduleReconnect, handleStreamDrop } from './connection.js';
import { fetchInitialMetadata, showPendingTrackTitle } from './metadata.js';
import { updateMediaSession } from './mediaSession.js';
import { stopRecording } from './recording.js';
import { PLAY_ICON_SVG, STOP_ICON_SVG } from '../../core/icons.js';
import { t } from '../../core/i18n.js';

// Every play, preview or stop starts a new attempt. The outcome of an older one
// (typically the AbortError of a play() that the next station interrupted) says
// nothing about the current stream, so its handlers are dropped.
let playAttempt = 0;

function beginAttempt() {
    const attempt = ++playAttempt;
    return (handler) => (...args) => {
        if (attempt === playAttempt) handler(...args);
    };
}

// Shared playback success / error handlers
function onPlaySuccess() {
    state.isPlaying = true;
    state.reconnectAttempts = 0;
    state.hadSuccessfulPlayback = true;
    clearTimeout(state.reconnectTimer);
    // Fade the audio in from silence to the user's chosen volume
    fadeTo(targetVolume());
    updatePlayButton();
    fetchInitialMetadata();
    // Build the audio graph (and resume it) so the equalizer applies even
    // when the visualizer is disabled.
    ensureAudioGraph();
    if (state.audioContext && state.audioContext.state === 'suspended') state.audioContext.resume();
    startVisualization();
    startLiveTimer();
    addToRecentlyPlayed(state.currentStation);
    reportStationClick(state.currentStation);
    updateMediaSession();
    showPendingTrackTitle();
    if ('mediaSession' in navigator) navigator.mediaSession.playbackState = 'playing';
}

function onPlayError(error) {
    console.error('Play error:', error);
    if (state.wantPlayback) {
        scheduleReconnect();
    } else {
        state.streamActive = false;
        state.isPlaying = false;
        updatePlayButton();
    }
}

// Build a hls.js loader that routes every request through the local CORS proxy
function getProxyHlsLoader() {
    if (state.proxyHlsLoader) return state.proxyHlsLoader;
    const BaseLoader = Hls.DefaultConfig.loader;
    state.proxyHlsLoader = class ProxyHlsLoader extends BaseLoader {
        load(context, config, callbacks) {
            const realUrl = context.url;
            const wrapped = Object.assign({}, callbacks, {
                onSuccess: (response, stats, ctx, networkDetails) => {
                    // Restore the real URL so hls.js resolves relative URIs correctly
                    if (response) response.url = realUrl;
                    if (ctx) ctx.url = realUrl;
                    callbacks.onSuccess(response, stats, ctx, networkDetails);
                }
            });
            context.url = getProxiedUrl(realUrl, true);
            super.load(context, config, wrapped);
        }
    };
    return state.proxyHlsLoader;
}

// Play a plain (non-HLS) stream through the <audio> element: MP3 and AAC via
// Media Source Extensions, anything else by handing the element the URL.
function playPlainStream(url, onSuccess, onError) {
    const playDirect = () => {
        // The rejected attempt may have made the element report an error, which
        // schedules a reconnect; this is the retry already.
        clearTimeout(state.reconnectTimer);
        // Route stream URL through local CORS proxy
        dom.audioPlayer.src = getProxiedUrl(url);
        dom.audioPlayer.play().then(onSuccess).catch(onError);
    };
    if (canUseMse(url)) playMse(url, onSuccess, onError, playDirect);
    else playDirect();
}

// Play an HLS (.m3u8) stream through hls.js
function playHlsStation(url, onSuccess, onError) {
    if (typeof Hls === 'undefined') {
        onError(new Error('hls.js not loaded (missing src/hls.min.js)'));
        return;
    }

    if (Hls.isSupported()) {
        // Ensure the source node taps the element before MSE attaches, so the
        // EQ chain stays in the path on WebKit.
        prepareAudioGraph();
        const hls = new Hls({
            enableWorker: false,
            loader: getProxyHlsLoader()
        });
        state.hls = hls;
        hls.loadSource(url);
        hls.attachMedia(dom.audioPlayer);
        hls.on(Hls.Events.MANIFEST_PARSED, () => {
            dom.audioPlayer.play().then(onSuccess).catch(onError);
        });
        hls.on(Hls.Events.ERROR, (evt, data) => {
            if (!data.fatal) return;
            if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
                hls.recoverMediaError();
            } else {
                // Includes network errors: hls.js has used up its own retries by
                // now, and startLoad() does not reload a manifest that never
                // arrived. The normal reconnect rebuilds the player instead.
                onError(new Error('HLS: ' + data.details));
            }
        });
    } else if (dom.audioPlayer.canPlayType('application/vnd.apple.mpegurl')) {
        // Native HLS support (e.g. Safari)
        dom.audioPlayer.src = getProxiedUrl(url);
        dom.audioPlayer.play().then(onSuccess).catch(onError);
    } else {
        onError(new Error('HLS is not supported'));
    }
}

// Whether to use the Rust-decoded PCM + AudioWorklet path. Needed on macOS
// (WebKit) for plain streams, where a network <audio> element does not feed the
// Web Audio graph, so the EQ/visualizer would otherwise be dead. HLS keeps the
// hls.js (MSE) path; Chromium keeps the simpler <audio> path.
function shouldUsePcmPath(station, url) {
    return isWebKit && state.proxyPort > 0 && !isHlsStream(station, url);
}

// Stop whichever of our own stream readers is running (MSE or PCM) and detach
// the worklet source.
function teardownStream() {
    stopMse();
    if (state.pcmAbort) {
        try { state.pcmAbort.abort(); } catch { /* noop */ }
        state.pcmAbort = null;
    }
    disconnectPcmWorklet();
    // masterGain is the last node before the destination on BOTH paths, and
    // playPcmStation drives it down to 0 so playback can fade in. Once the
    // worklet is gone, setOutputLevel() addresses audioPlayer.volume instead
    // and would never raise it again — leaving the <audio> path routed through
    // a muted master. Hand the master back as a transparent stage.
    if (state.masterGain) state.masterGain.gain.value = 1;
}

// Read the /pcm response: parse the small header, then forward interleaved
// stereo f32 frames to the worklet. Calls onSuccess once audio starts flowing.
// If the stream ends without ever producing audio (codec the backend can't
// decode) it calls onUnsupported so the caller can fall back to <audio>; if it
// drops after audio started, it triggers the normal reconnect.
async function pumpPcm(reader, node, abort, onSuccess, onUnsupported) {
    let headerParsed = false;
    let started = false;
    let carry = new Uint8Array(0);
    const FRAME_BYTES = 8; // stereo: 2 × f32

    const concat = (a, b) => {
        const c = new Uint8Array(a.length + b.length);
        c.set(a, 0);
        c.set(b, a.length);
        return c;
    };

    try {
        while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            let buf = value && value.length ? concat(carry, value) : carry;

            if (!headerParsed) {
                if (buf.length < 9) { carry = buf; continue; }
                // Header: "PCM1" + sampleRate u32le + channels u8. We always
                // resample to 48 kHz stereo, so the values are informational.
                headerParsed = true;
                buf = buf.subarray(9);
            }

            const usable = buf.length - (buf.length % FRAME_BYTES);
            if (usable > 0) {
                const ab = buf.buffer.slice(buf.byteOffset, buf.byteOffset + usable);
                const samples = new Float32Array(ab); // host is little-endian
                node.port.postMessage({ type: 'pcm', samples }, [samples.buffer]);
                carry = buf.slice(usable);
                if (!started) { started = true; onSuccess(); }
            } else {
                carry = buf.slice();
            }
        }
        if (abort.signal.aborted || !state.wantPlayback) return;
        if (!started) {
            // No audio ever decoded — the backend couldn't handle this codec.
            onUnsupported();
        } else {
            // Upstream ended mid-play — reconnect.
            handleStreamDrop('pcm stream ended');
        }
    } catch (e) {
        if (e.name === 'AbortError' || abort.signal.aborted) return;
        if (!started) { onUnsupported(); return; }
        onPlayError(e);
    }
}

// Play a plain stream via the Rust /pcm endpoint + AudioWorklet (macOS path).
// onUnsupported falls back to the <audio> path when decoding isn't possible.
async function playPcmStation(url, onSuccess, onUnsupported) {
    const attempt = playAttempt;
    try {
        await ensurePcmWorklet();
        if (state.audioContext.state === 'suspended') await state.audioContext.resume();
        // Another station was picked meanwhile; it owns the worklet now.
        if (attempt !== playAttempt) return;

        const node = connectPcmWorklet();
        state.workletActive = true;
        // Start silent on the master gain so playback can fade in.
        cancelFade();
        if (state.masterGain) state.masterGain.gain.value = 0;

        const abort = new AbortController();
        state.pcmAbort = abort;
        const resp = await fetch(getProxyPcmUrl(url), { signal: abort.signal });
        if (!resp.ok || !resp.body) throw new Error('PCM HTTP ' + resp.status);

        pumpPcm(resp.body.getReader(), node, abort, onSuccess, onUnsupported);
    } catch (e) {
        if (e.name === 'AbortError') return;
        // Setup/fetch failed before any audio — fall back to <audio>.
        onUnsupported(e);
    }
}

// Play current station
export function playStation() {
    if (!state.currentStation) return;

    const ifCurrent = beginAttempt();
    state.wantPlayback = true;
    state.streamActive = true;
    state.lastTrackTitle = '';
    state.pendingTrackTitle = '';
    // Clear any stale "unverified TLS" warning from the previous stream.
    state.insecureStream = false;
    updateInsecureBadge();
    clearTimeout(state.reconnectTimer);
    setConnectionState('connecting');

    // Start silent so playback can fade in once the stream begins
    cancelFade();
    dom.audioPlayer.volume = 0;

    // Tear down any previous HLS instance / PCM stream before switching
    if (state.hls) {
        state.hls.destroy();
        state.hls = null;
    }
    teardownStream();

    const streamUrl = state.currentStation.url_resolved || state.currentStation.url;
    const station = state.currentStation;
    const onSuccess = ifCurrent(onPlaySuccess);
    const onError = ifCurrent(onPlayError);

    if (shouldUsePcmPath(station, streamUrl)) {
        playPcmStation(streamUrl, onSuccess, ifCurrent(() => {
            console.warn('PCM path unavailable, falling back to <audio>');
            teardownStream();
            playViaMediaElement(streamUrl, station, onSuccess, onError);
        }));
        return;
    }

    playViaMediaElement(streamUrl, station, onSuccess, onError);
}

// Play a stream through the <audio> element (Chromium path, macOS HLS, or a
// fallback when PCM decoding is unavailable). Builds/resumes the audio graph
// before play() so the EQ chain is in the signal path.
function playViaMediaElement(streamUrl, station, onSuccess, onError) {
    cancelFade();
    dom.audioPlayer.volume = 0;
    prepareAudioGraph();

    if (isHlsStream(station, streamUrl)) {
        playHlsStation(streamUrl, onSuccess, onError);
    } else {
        playPlainStream(streamUrl, onSuccess, onError);
    }
}

// Stop playback
export function stopStation() {
    beginAttempt(); // drop the outcome of a connection still in progress
    state.wantPlayback = false;
    state.streamActive = false;
    state.reconnectAttempts = 0;
    state.hadSuccessfulPlayback = false;
    clearTimeout(state.reconnectTimer);
    if (state.isRecording) stopRecording();

    // Cut the stream and tear everything down once the fade-out finishes
    const finalize = () => {
        dom.audioPlayer.pause();
        if (state.hls) {
            state.hls.destroy();
            state.hls = null;
        }
        teardownStream();
        dom.audioPlayer.src = '';
        // Leave the element at the user's level for the next play
        dom.audioPlayer.volume = targetVolume();
        stopVisualization();
    };

    state.isPlaying = false;
    updatePlayButton();
    if ('mediaSession' in navigator) navigator.mediaSession.playbackState = 'paused';
    stopLiveTimer();
    dom.nowPlayingTrack.textContent = '';
    dom.nowPlayingTrack.classList.remove('marquee');
    if (dom.previewBtn) {
        dom.previewBtn.textContent = t('Preview');
    }

    // Smoothly fade the audio out before stopping (visualizer keeps animating)
    fadeTo(0, finalize);
}

// Toggle play/pause
export async function togglePlay() {
    if (state.isPlaying) {
        stopStation();
    } else if (state.currentStation) {
        playStation();
    } else {
        // Lazy import avoids a load-time cycle with stations.js
        const { searchStations } = await import('../stations.js');
        await searchStations('', 'pop');
        if (state.currentStationsList.length > 0) {
            const firstItem = document.querySelector('.station-item');
            selectStation(state.currentStationsList[0], firstItem);
        }
    }
}

// Update play button appearance
export function updatePlayButton() {
    if (state.isPlaying) {
        dom.playIcon.innerHTML = STOP_ICON_SVG;
        dom.playBtn.classList.add('playing');
    } else {
        dom.playIcon.innerHTML = PLAY_ICON_SVG;
        dom.playBtn.classList.remove('playing');
    }
    // The icon is the only visual cue — mirror it in the accessible name.
    dom.playBtn.setAttribute('aria-label', t(state.isPlaying ? 'Stop' : 'Play'));
    // Drive the LIVE badges and the "ON AIR" indicator
    dom.appContainer.classList.toggle('playing', state.isPlaying);
    updateBrandStatus();
    // Keep the "Unverified" badge in sync (hides when stopped).
    updateInsecureBadge();
}

// Report a play to Radio Browser (improves their click/popularity stats).
// Only catalog stations have a real UUID; skip custom/preview/somafm entries.
function reportStationClick(station) {
    if (!station || !station.stationuuid) return;
    const uuid = station.stationuuid;
    if (uuid.startsWith('custom_') || uuid.startsWith('preview_') ||
        uuid.startsWith('somafm_') || uuid.startsWith('m3u_')) return;

    apiFetch(`/url/${uuid}`).catch(e => console.warn('Click report failed:', e.message));
}

// Select and play a station
export function selectStation(station, itemElement) {
    // Recording follows one station, so switching away from it ends the capture.
    // This lives here rather than in playStation(), which is also the reconnect
    // entry point — stopping there ended the recording on every passing network
    // glitch, silently, while playback itself recovered.
    const switchingAway = state.currentStation
        && state.currentStation.stationuuid !== station.stationuuid;
    if (state.isRecording && switchingAway) stopRecording();

    // A different station starts with a clean reconnect history.
    state.hadSuccessfulPlayback = false;
    state.reconnectAttempts = 0;
    state.currentStation = station;
    state.lastStation = station;
    saveSetting('lastStation', station);

    setStationName(station.name);
    updateMetadata(station);
    updateCurrentStationInfo();

    dom.stationLogo.classList.remove('hidden');
    applyLogo(dom.stationLogo, station);
    if (dom.trackCardThumb) dom.trackCardThumb.style.backgroundImage = cssUrl(resolveLogoSrc(station));

    document.querySelectorAll('.station-item').forEach(item => {
        item.classList.remove('active');
    });
    if (itemElement) itemElement.classList.add('active');

    // Also update active in recently played items
    document.querySelectorAll('.recent-item').forEach(item => {
        item.classList.remove('active');
    });

    playStation();
}

// The rendered row for a station, wherever it currently lives — search results,
// favourites, My Stations or the recently-played strip. Previously prev/next
// indexed `dom.stationsList` positionally, but `currentStationsList` is swapped
// to the custom or recently-played array when playback starts from those lists,
// and those render into different containers: the highlight landed on an
// unrelated row, and when the index ran past the search list nothing was
// selected at all even though the index had already moved.
function rowForStation(station) {
    if (!station || !station.stationuuid) return null;
    return document.querySelector(`[data-stationuuid="${CSS.escape(station.stationuuid)}"]`);
}

function stepStation(delta) {
    const list = state.currentStationsList;
    if (list.length === 0) return;

    state.currentStationIndex = (state.currentStationIndex + delta + list.length) % list.length;
    const station = list[state.currentStationIndex];
    if (!station) return;
    // selectStation tolerates a missing row (the station may not be rendered
    // anywhere right now); playback must not depend on the list being visible.
    selectStation(station, rowForStation(station));
}

// Navigate to next station
export function nextStation() {
    stepStation(1);
}

// Navigate to previous station
export function prevStation() {
    stepStation(-1);
}

// Preview a custom station URL (test playback from the Custom tab)
export function previewCustomUrl() {
    if (state.isPlaying && state.currentStation && state.currentStation.stationuuid &&
        state.currentStation.stationuuid.startsWith('preview_')) {
        stopStation();
        dom.previewBtn.textContent = t('Preview');
        return;
    }

    const url = dom.customUrlInput.value.trim();
    if (!url) {
        toast('Enter a stream URL', 'error');
        return;
    }

    // A preview replaces whatever was playing, so any reconnect the previous
    // stream had queued must be dropped. Otherwise a timer scheduled seconds
    // earlier fires mid-preview and restarts playback through the full
    // reconnect path, leaving the button stuck on "Stop" and the status line
    // counting retries for a stream the user already walked away from.
    clearTimeout(state.reconnectTimer);
    state.wantPlayback = false;
    const ifCurrent = beginAttempt();
    state.streamActive = true;
    state.pendingTrackTitle = '';
    state.insecureStream = false;
    updateInsecureBadge();

    const name = dom.customNameInput.value.trim() || 'Preview';
    const favicon = getFaviconFromUrl(url);

    const tempStation = {
        stationuuid: 'preview_' + Date.now(),
        name: name,
        url: url,
        url_resolved: url,
        tags: dom.customGenreInput.value.trim(),
        country: 'Preview',
        favicon: favicon
    };

    state.currentStation = tempStation;
    setStationName(name + ' (Test)');

    dom.stationLogo.classList.remove('hidden');
    applyLogo(dom.stationLogo, tempStation);

    updateCurrentStationInfo();

    // Tear down any previous HLS instance / PCM stream
    if (state.hls) {
        state.hls.destroy();
        state.hls = null;
    }
    teardownStream();

    // Start silent so the preview can fade in
    cancelFade();
    dom.audioPlayer.volume = 0;

    const onPreviewOk = ifCurrent(() => {
        state.isPlaying = true;
        fadeTo(targetVolume());
        updatePlayButton();
        ensureAudioGraph();
        if (state.audioContext && state.audioContext.state === 'suspended') state.audioContext.resume();
        startVisualization();
        showPendingTrackTitle();
        dom.previewBtn.textContent = t('Stop');
    });
    const onPreviewError = ifCurrent((error) => {
        console.error('Preview error:', error);
        toast('Failed to play URL: ' + (error && error.message ? error.message : error), 'error');
        state.streamActive = false;
        state.isPlaying = false;
        updatePlayButton();
        dom.previewBtn.textContent = t('Preview');
    });

    const previewViaMediaElement = () => {
        cancelFade();
        dom.audioPlayer.volume = 0;
        prepareAudioGraph();
        if (isHlsStream(tempStation, url)) {
            playHlsStation(url, onPreviewOk, onPreviewError);
        } else {
            playPlainStream(url, onPreviewOk, onPreviewError);
        }
    };

    if (shouldUsePcmPath(tempStation, url)) {
        playPcmStation(url, onPreviewOk, ifCurrent(() => {
            teardownStream();
            previewViaMediaElement();
        }));
        return;
    }

    previewViaMediaElement();
}

// --- Live timer -------------------------------------------------------------

function startLiveTimer() {
    stopLiveTimer();
    state.liveTimerSeconds = 0;
    if (dom.liveTimer) dom.liveTimer.textContent = formatTimer(0);
    state.liveTimerInterval = setInterval(() => {
        state.liveTimerSeconds++;
        if (dom.liveTimer) dom.liveTimer.textContent = formatTimer(state.liveTimerSeconds);
    }, 1000);
}

function stopLiveTimer() {
    if (state.liveTimerInterval) {
        clearInterval(state.liveTimerInterval);
        state.liveTimerInterval = null;
    }
}
